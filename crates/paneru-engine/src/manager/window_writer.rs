//! Moves, resizes, and raises windows off the engine frame.
//!
//! An accessibility write is a synchronous round-trip served on the main
//! thread of the window's app, and a busy app holds it for hundreds of
//! milliseconds. Writing inline made every frame wait for the slowest app it
//! touched, freezing the whole strip mid-swipe. Instead the engine asks for a
//! frame through [`FrameWrites`], which records it at once, and
//! [`WindowWriters`] carries the write to the app on a thread for that app.
//!
//! A writer keeps only the newest frame asked for each window. Frames asked
//! for while an earlier write is still in flight replace each other, so a
//! slow app skips positions it could not keep up with instead of replaying
//! them late.
//!
//! A writer finishes its app only once no write has come for a settle time,
//! so the frames of one motion do not each pay for the finish.
//!
//! A raise is an accessibility call the app serves the same way, so it
//! queues on the same writer and runs before the writes taken with it. A
//! writer keeps only the newest raise asked for, because raising a window
//! of the frontmost app also focuses it, and an older raise landing late
//! would take focus back from the newer one.
//!
//! A read is a round-trip too: a busy app leaves it unanswered for the whole
//! accessibility timeout, and an engine frame that waited on it stopped every
//! app's windows. The engine asks such questions through
//! [`WindowWriters::ask`] instead. The writer answers them after the raise
//! and writes taken with them, and the engine picks the [`Answer`] up on a
//! later frame.

use bevy::math::IRect;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, trace, warn};

use crate::errors::{Error, Result};
use crate::manager::{Origin, Size};
use crate::platform::Pid;

/// How long reading a window's frame waits for the engine's own write to it
/// to land. Reading before then would see the frame the window is leaving.
pub const LANDING_TIMEOUT: Duration = Duration::from_millis(250);

/// A write the app takes longer than this to answer is logged, as the
/// motion or cover waiting on it shows it late.
const SLOW_WRITE: Duration = Duration::from_millis(100);

/// The calls one app's writer makes, kept apart from the queueing so tests
/// can stand in a fake app.
pub trait WriteSink: Send + 'static {
    /// What the sink needs to address one window.
    type Window: Send + 'static;
    fn set_position(&mut self, window: &Self::Window, origin: Origin);
    /// Moves `window` back to `origin` when unwinding a temporary offscreen
    /// resize-staging move during conflict cancellation. Unlike
    /// [`Self::set_position`], this bypasses cancellation gating so a staged
    /// window is never left offscreen.
    fn restore_position(&mut self, window: &Self::Window, origin: Origin) {
        self.set_position(window, origin);
    }
    fn set_size(&mut self, window: &Self::Window, size: Size);
    fn read_frame(&mut self, window: &Self::Window) -> Option<IRect>;
    /// Brings the window in front of its app's other windows.
    fn raise(&mut self, window: &Self::Window);
    /// Whether the app left a position or size write unanswered since the
    /// last call. An app that does not answer in time may never apply it.
    fn take_unanswered(&mut self) -> bool {
        false
    }
    /// Runs once no write has come for the writer's settle time, or when a
    /// flush asks for it.
    fn finish(&mut self);
}

/// How long the engine frame waits for an app to answer a question, so an
/// app that answers at once is read in the same frame, as before questions
/// went to its writer. Most apps answer within a millisecond or two.
const ANSWER_WAIT: Duration = Duration::from_millis(8);

/// How long the engine does not wait at all on an app that took longer than
/// [`ANSWER_WAIT`]. A busy app stays busy for hundreds of milliseconds, and
/// waiting on each of its windows in turn would add up within one frame.
const BUSY_FOR: Duration = Duration::from_millis(250);

/// The app's answer to a question asked through [`WindowWriters::ask`],
/// once its writer has asked the app.
pub struct Answer<T>(Arc<(Mutex<Option<T>>, Condvar)>);

impl<T> Answer<T> {
    /// An answer known without asking the app.
    pub fn ready(value: T) -> Self {
        Self(Arc::new((Mutex::new(Some(value)), Condvar::new())))
    }

    fn waiting() -> Self {
        Self(Arc::new((Mutex::new(None), Condvar::new())))
    }

    fn give(slot: &Weak<(Mutex<Option<T>>, Condvar)>, value: T) {
        if let Some(slot) = slot.upgrade() {
            *lock(&slot.0) = Some(value);
            slot.1.notify_all();
        }
    }

    /// Waits up to `timeout` for the app to give the answer. Returns whether
    /// it did.
    fn wait(&self, timeout: Duration) -> bool {
        let given = lock(&self.0.0);
        self.0
            .1
            .wait_timeout_while(given, timeout, |given| given.is_none())
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .is_some()
    }

    /// The answer, once the app gave it. Each answer is taken once.
    pub fn take(&self) -> Option<T> {
        lock(&self.0.0).take()
    }
}

impl<T> fmt::Debug for Answer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let given = lock(&self.0.0).is_some();
        f.debug_tuple("Answer").field(&given).finish()
    }
}

/// A question for an app, answered on its writer.
type Question = Box<dyn FnOnce() + Send>;

/// Names the writes of one window handle. A window whose app replaced its AX
/// element gets a new handle and so a new key, and never waits on writes
/// still addressed to the old element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WriteKey(u64);

impl WriteKey {
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The newest frame asked for one window, and which parts of it to write.
pub struct PendingWrite<W> {
    pub window: W,
    /// The observed/tracked frame before the oldest request not yet written.
    /// Resize staging compares the app's partial result against it.
    pub from: IRect,
    /// The last frame delivered to the app before this write (incorporating
    /// any unseen async write), used for unanswered rollback.
    pub rollback_from: IRect,
    pub to: IRect,
    pub position: bool,
    pub size: bool,
    /// Whether a write of both parts moves before it sizes even when the
    /// window grows. A write that lands under a picture cover asks for it:
    /// nothing shows the gap a move opens, and a window sized where it will
    /// sit is laid out once, where one sized past a display edge first is
    /// limited there and laid out again after the move.
    pub move_first: bool,
    /// The size the app last took, if smaller than the engine asked for.
    /// The engine only writes a size when it changes, so the writer asks for
    /// it again after each later move, as the app may allow it at the new
    /// position. The window's handle shares this, so it goes away with the
    /// window.
    pub size_limited: Arc<Mutex<Option<Size>>>,
}

impl<W> PendingWrite<W> {
    /// Orders a batch from the back of the motion to the front. A window that
    /// moves first then overlaps the window ahead of it until that one moves,
    /// instead of leaving the desktop showing between them.
    fn back_first(&self) -> i32 {
        if self.to.min.x < self.from.min.x {
            -self.to.min.x
        } else {
            self.to.min.x
        }
    }

    /// Takes on a newer request for the same window, keeping the frame the
    /// window had before the older one.
    fn merge(&mut self, newer: Self) {
        self.window = newer.window;
        self.to = newer.to;
        self.position |= newer.position;
        self.size |= newer.size;
        self.move_first |= newer.move_first;
    }

    /// Inherits parts and rollback from an earlier unanswered write.
    fn inherit_unanswered(
        &mut self,
        from: IRect,
        rollback_from: IRect,
        position: bool,
        size: bool,
        move_first: bool,
    ) {
        self.from = from;
        self.rollback_from = rollback_from;
        self.position |= position;
        self.size |= size;
        self.move_first |= move_first;
    }
}

/// Writes one window's frame. A write of both parts sets the size at the
/// old position, then the position, then the size again if the app limited
/// it at the old position. A write that only narrows a column moves it
/// first, so the window covers where it lands until the size follows.
/// Returns the frame read back after a size was written, if any read
/// succeeded.
pub fn apply<S: WriteSink>(sink: &mut S, write: &PendingWrite<S::Window>) -> Option<IRect> {
    apply_from_until(sink, write, write.from.size(), &|| false).0
}

/// [`apply`] for a window that has the size `taken`, which an app that
/// limited the size gave it in place of the size in `write.from`.
/// Returns `(observed_frame, moved)` where `moved` is `true` if a position
/// write or offscreen resize-staging move was issued.
/// Stops before the next Accessibility call once `aborted()` returns `true`.
fn apply_from_until<S: WriteSink>(
    sink: &mut S,
    write: &PendingWrite<S::Window>,
    taken: Size,
    aborted: &impl Fn() -> bool,
) -> (Option<IRect>, bool) {
    if aborted() {
        return (None, false);
    }
    let window = &write.window;
    let size = write.to.size();
    let narrows = size.x < taken.x && write.to.min.y == write.from.min.y;
    match (write.position, write.size) {
        (true, true) if narrows || write.move_first => {
            sink.set_position(window, write.to.min);
            if aborted() {
                return (None, true);
            }
            let moved = IRect::from_corners(write.to.min, write.to.min + taken);
            (
                resize_until(sink, window, moved, size, write.to.min, aborted).frame,
                true,
            )
        }
        (true, true) => {
            // A size staged offscreen ends at the target position, not back
            // where the window was: each move after a large resize waits for
            // the app to draw at its new size, which can take a busy browser
            // hundreds of milliseconds.
            let resized = resize_until(sink, window, write.from, size, write.to.min, aborted);
            if aborted() {
                return (resized.frame, resized.placed);
            }
            if !resized.placed {
                sink.set_position(window, write.to.min);
            }
            if aborted() {
                return (resized.frame, true);
            }
            let frame = match resized.frame {
                Some(observed) if observed.size() != size => {
                    let moved = IRect::from_corners(write.to.min, write.to.min + observed.size());
                    resize_until(sink, window, moved, size, write.to.min, aborted).frame
                }
                observed => observed
                    .map(|frame| IRect::from_corners(write.to.min, write.to.min + frame.size())),
            };
            (frame, true)
        }
        (true, false) => {
            sink.set_position(window, write.to.min);
            (None, true)
        }
        (false, true) => {
            let resized = resize_until(sink, window, write.from, size, write.to.min, aborted);
            (resized.frame, resized.placed)
        }
        (false, false) => (None, false),
    }
}

/// What [`resize_until`] left the window at.
struct Resized {
    /// The last frame read back, if any read succeeded.
    frame: Option<IRect>,
    /// Whether the window was staged offscreen and so already put at the
    /// origin it was given.
    placed: bool,
}

#[cfg(test)]
fn resize<S: WriteSink>(
    sink: &mut S,
    window: &S::Window,
    from: IRect,
    size: Size,
    origin: Origin,
) -> Resized {
    resize_until(sink, window, from, size, origin, &|| false)
}

/// Sets `size`, and retries from an offscreen origin while the app only
/// partly applies a wider size, then puts a staged window at `origin`,
/// unless the last staging origin already was `origin`.
/// Stops before the next Accessibility call once `aborted()` returns `true`.
fn resize_until<S: WriteSink>(
    sink: &mut S,
    window: &S::Window,
    from: IRect,
    size: Size,
    origin: Origin,
    aborted: &impl Fn() -> bool,
) -> Resized {
    if aborted() {
        return Resized {
            frame: None,
            placed: false,
        };
    }
    sink.set_size(window, size);

    let mut observed = from;
    let mut last = None;
    let mut staged = None;
    let mut saw_staged = false;
    let abort_staged = |sink: &mut S, staged: Option<Origin>, frame| {
        if staged.is_some() {
            sink.restore_position(window, from.min);
        }
        Resized {
            frame,
            placed: false,
        }
    };
    for attempt in 1..=3 {
        if aborted() {
            return abort_staged(sink, staged, last);
        }
        let Some(actual) = sink.read_frame(window) else {
            break;
        };
        if staged == Some(actual.min) {
            saw_staged = true;
        }
        last = Some(actual);
        let Some(staging_origin) = resize_staging_origin(observed, actual, size.x) else {
            break;
        };
        debug!(
            attempt,
            requested_width = size.x,
            actual_width = actual.width(),
            staging_x = staging_origin.x,
            "retrying partially constrained AX resize from an offscreen origin"
        );
        observed = actual;
        if aborted() {
            return abort_staged(sink, staged, last);
        }
        sink.set_position(window, staging_origin);
        staged = Some(staging_origin);
        saw_staged = false;
        if aborted() {
            return abort_staged(sink, staged, last);
        }
        sink.set_size(window, size);
    }

    if staged.is_none() {
        return Resized {
            frame: last,
            placed: false,
        };
    }
    if aborted() {
        return abort_staged(sink, staged, last);
    }
    let settled = sink.read_frame(window);
    if let Some(settled) = settled {
        debug!(
            requested_width = size.x,
            actual_width = settled.width(),
            "completed staged AX resize"
        );
        last = Some(settled);
    }
    if aborted() {
        return abort_staged(sink, staged, last);
    }
    if staged.is_some_and(|s| s != origin && !saw_staged)
        || settled.is_none_or(|frame| frame.min != origin)
    {
        sink.set_position(window, origin);
        if aborted() {
            return abort_staged(sink, staged, last);
        }
    }
    Resized {
        frame: last.map(|frame| IRect::from_corners(origin, origin + frame.size())),
        placed: true,
    }
}

/// macOS may partially apply an AX width increase when the requested right edge
/// would be far outside the display. Moving the partial result left by the
/// missing width before retrying gives `WindowServer` enough offscreen room.
///
/// Only retry when the first attempt actually grew the window. Fixed-size apps
/// otherwise look identical to this failure mode and must not be moved offscreen.
fn resize_staging_origin(
    previous_frame: IRect,
    actual_frame: IRect,
    target_width: i32,
) -> Option<Origin> {
    let actual_width = actual_frame.width();
    (actual_width > previous_frame.width() && actual_width < target_width).then(|| {
        actual_frame
            .min
            .with_x(actual_frame.min.x - (target_width - actual_width))
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One writer thread per app, each started on its first write and stopped
/// once it has had nothing to do for `idle`. Writes to one app queue on its
/// main thread anyway, and apps must not wait on each other.
pub struct WindowWriters<S: WriteSink> {
    shared: Arc<Shared<S>>,
}

/// A write whose initial attempt and retry both went unanswered by the app,
/// which may still have applied any part of it. Recorded under the mailbox
/// lock until the window's next write takes on its `from` and parts.
#[derive(Clone, Copy, Debug)]
struct UnansweredWrite {
    from: IRect,
    rollback_from: IRect,
    position: bool,
    size: bool,
    move_first: bool,
}

impl UnansweredWrite {
    fn of<W>(write: &PendingWrite<W>) -> Self {
        Self {
            from: write.from,
            rollback_from: write.rollback_from,
            position: write.position,
            size: write.size,
            move_first: write.move_first,
        }
    }
}

struct Shared<S: WriteSink> {
    /// Lock order: this map, then a mailbox's queue, then `unanswered`. A push
    /// holds the map while it queues, and an idle writer holds it while it
    /// checks its queue is still empty and leaves, so a push never lands in a
    /// writer that has already gone.
    writers: Mutex<HashMap<Pid, Arc<Mailbox<S::Window>>>>,
    /// Latched under `writers` by [`WindowWriters::abort_and_finish`] during
    /// conflict shutdown so active writers stop before their next AX call and
    /// no new writers, queued work, or inline fallbacks start.
    aborted: AtomicBool,
    open_sink: Box<dyn Fn(Option<Pid>) -> S + Send + Sync>,
    idle: Duration,
    settle: Duration,
    /// Until when the engine does not wait on each app that missed an
    /// [`ANSWER_WAIT`].
    busy: Mutex<HashMap<Pid, Instant>>,
    /// Per-window fallback when both a write and its retry went unanswered.
    unanswered: Mutex<HashMap<WriteKey, UnansweredWrite>>,
}

struct Mailbox<W> {
    queue: Mutex<Queue<W>>,
    /// Signalled when a write is queued.
    work: Condvar,
    /// Signalled when a batch has been written.
    landed: Condvar,
    /// Counts the calls of [`Self::cancel`], and changes only under `queue`.
    cancels: AtomicU64,
}

struct Queue<W> {
    pending: HashMap<WriteKey, PendingWrite<W>>,
    in_flight: HashSet<WriteKey>,
    /// The newest window asked to raise.
    raise: Option<W>,
    /// The writer is raising the window it took from `raise`.
    raising: bool,
    /// The writer has taken writes since its sink last finished.
    needs_finish: bool,
    /// A flush waits for the writer to finish its sink.
    finish_now: bool,
    /// Questions for the app, asked after the raise and writes taken with
    /// them.
    questions: Vec<Question>,
    /// Number of popped `questions` currently executing on the writer thread.
    questions_in_flight: usize,
}

impl<W> Queue<W> {
    fn holds(&self, key: WriteKey) -> bool {
        self.pending.contains_key(&key) || self.in_flight.contains(&key)
    }

    fn writes_landed(&self) -> bool {
        self.pending.is_empty() && self.in_flight.is_empty() && self.has_no_raises()
    }

    fn is_empty(&self) -> bool {
        self.writes_landed() && self.questions.is_empty() && self.questions_in_flight == 0
    }

    fn has_work(&self) -> bool {
        !self.pending.is_empty() || self.raise.is_some() || !self.questions.is_empty()
    }

    fn has_no_raises(&self) -> bool {
        self.raise.is_none() && !self.raising
    }

    fn is_finished(&self) -> bool {
        self.is_empty() && !self.needs_finish
    }

    fn discard(&mut self) {
        self.pending.clear();
        self.raise = None;
        self.questions.clear();
    }
}

/// What a writer does next.
enum Next<W> {
    /// Raises `raise`, then writes a batch, then asks `questions`.
    Write {
        raise: Option<W>,
        batch: HashMap<WriteKey, PendingWrite<W>>,
        questions: Vec<Question>,
        /// [`Mailbox::cancels`] when they were taken. They are void once it
        /// differs.
        cancels: u64,
    },
    /// Finishes the sink.
    Finish,
    /// Leaves, as nothing came for the idle time.
    Leave,
}

impl<W> Mailbox<W> {
    fn new() -> Self {
        Self {
            queue: Mutex::new(Queue {
                pending: HashMap::new(),
                in_flight: HashSet::new(),
                raise: None,
                raising: false,
                needs_finish: false,
                finish_now: false,
                questions: Vec::new(),
                questions_in_flight: 0,
            }),
            work: Condvar::new(),
            landed: Condvar::new(),
            cancels: AtomicU64::new(0),
        }
    }

    /// Takes every queued raise, write, and question. With none, waits
    /// `settle` and then finishes a sink that has had writes, or waits
    /// `idle` and then leaves.
    fn next(&self, idle: Duration, settle: Duration) -> Next<W> {
        let mut queue = lock(&self.queue);
        let deadline = Instant::now() + if queue.needs_finish { settle } else { idle };
        loop {
            if queue.has_work() {
                let raise = queue.raise.take();
                queue.raising = raise.is_some();
                let batch = std::mem::take(&mut queue.pending);
                queue.in_flight.extend(batch.keys().copied());
                // A raise or question alone needs no finish.
                queue.needs_finish |= !batch.is_empty();
                let questions = std::mem::take(&mut queue.questions);
                queue.questions_in_flight = questions.len();
                return Next::Write {
                    raise,
                    batch,
                    questions,
                    cancels: self.cancels(),
                };
            }
            if queue.needs_finish && queue.finish_now {
                queue.finish_now = false;
                return Next::Finish;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return if queue.needs_finish {
                    Next::Finish
                } else {
                    Next::Leave
                };
            }
            queue = self
                .work
                .wait_timeout(queue, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn land(&self) {
        let mut queue = lock(&self.queue);
        queue.in_flight.clear();
        queue.raising = false;
        drop(queue);
        self.landed.notify_all();
    }

    fn questions_done(&self) {
        let mut queue = lock(&self.queue);
        queue.questions_in_flight = 0;
        drop(queue);
        self.landed.notify_all();
    }

    fn finished(&self) {
        let mut queue = lock(&self.queue);
        queue.needs_finish = false;
        if queue.pending.is_empty() {
            queue.finish_now = false;
        }
        drop(queue);
        self.landed.notify_all();
    }

    fn cancels(&self) -> u64 {
        self.cancels.load(Ordering::Acquire)
    }

    /// Discards what is queued, and stops what the writer has taken before its
    /// next AX call. What is queued after this goes out as usual.
    fn cancel(&self) {
        let mut queue = lock(&self.queue);
        queue.discard();
        self.cancels.fetch_add(1, Ordering::Release);
        drop(queue);
        self.landed.notify_all();
    }

    /// Discards queued frame writes, raises, and questions, then asks the
    /// writer to finish its sink once any in-flight AX call returns.
    fn discard_and_finish(&self) {
        let mut queue = lock(&self.queue);
        queue.discard();
        if queue.needs_finish {
            queue.finish_now = true;
            drop(queue);
            self.work.notify_one();
        } else {
            drop(queue);
            self.landed.notify_all();
        }
    }

    /// Asks the writer to finish its sink once nothing is queued.
    fn finish_soon(&self) {
        let mut queue = lock(&self.queue);
        if queue.needs_finish || !queue.pending.is_empty() {
            queue.finish_now = true;
            drop(queue);
            self.work.notify_one();
        }
    }

    fn wait_until(&self, deadline: Instant, done: impl Fn(&Queue<W>) -> bool) -> bool {
        let mut queue = lock(&self.queue);
        while !done(&queue) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            queue = self
                .landed
                .wait_timeout(queue, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

struct QuestionsGuard<'a, W>(&'a Mailbox<W>);

impl<W> Drop for QuestionsGuard<'_, W> {
    fn drop(&mut self) {
        self.0.questions_done();
    }
}

impl<S: WriteSink> Shared<S> {
    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    /// Writes one window's frame through `sink`, asking again for a size
    /// the app limited before. Returns whether the app left a part of it
    /// unanswered.
    #[cfg(test)]
    fn write(sink: &mut S, write: &mut PendingWrite<S::Window>) -> bool {
        Self::write_until(sink, write, &|| false)
    }

    /// [`Self::write`] that stops before the next Accessibility call once
    /// `aborted()` returns `true`. Sets `write.position` if a size-only write
    /// issued an offscreen resize-staging move so retry and unanswered tracking
    /// know position was touched.
    fn write_until(
        sink: &mut S,
        write: &mut PendingWrite<S::Window>,
        aborted: &impl Fn() -> bool,
    ) -> bool {
        if aborted() {
            return false;
        }
        let limited = *lock(&write.size_limited);
        let (observed, moved) = match limited {
            // The app limited the size at the old position, so ask again
            // only at the new one.
            Some(taken) if !write.size => {
                sink.set_position(&write.window, write.to.min);
                if aborted() {
                    return false;
                }
                let moved = IRect::from_corners(write.to.min, write.to.min + taken);
                (
                    resize_until(
                        sink,
                        &write.window,
                        moved,
                        write.to.size(),
                        write.to.min,
                        aborted,
                    )
                    .frame,
                    true,
                )
            }
            Some(taken) => apply_from_until(sink, write, taken, aborted),
            None => apply_from_until(sink, write, write.from.size(), aborted),
        };
        write.position |= moved;
        if aborted() {
            return false;
        }
        if write.size || limited.is_some() {
            *lock(&write.size_limited) = observed
                .map(|frame| frame.size())
                .filter(|&taken| taken != write.to.size());
        }
        sink.take_unanswered()
    }

    fn mailbox(&self, pid: Pid) -> Option<Arc<Mailbox<S::Window>>> {
        lock(&self.writers).get(&pid).cloned()
    }

    /// Removes an idle writer, unless a write or raise arrived since it
    /// gave up waiting.
    fn retire(&self, pid: Pid, mailbox: &Arc<Mailbox<S::Window>>) -> bool {
        let mut writers = lock(&self.writers);
        let queue = lock(&mailbox.queue);
        if queue.has_work() {
            return false;
        }
        drop(queue);
        if writers
            .get(&pid)
            .is_some_and(|current| Arc::ptr_eq(current, mailbox))
        {
            writers.remove(&pid);
        }
        true
    }

    fn run(&self, pid: Pid, mailbox: &Arc<Mailbox<S::Window>>) {
        let mut sink = (self.open_sink)(Some(pid));
        loop {
            match mailbox.next(self.idle, self.settle) {
                Next::Write {
                    raise,
                    batch,
                    questions,
                    cancels,
                } => {
                    let stopped = || self.is_aborted() || mailbox.cancels() != cancels;
                    let questions_guard = (!questions.is_empty()).then(|| QuestionsGuard(mailbox));
                    objc2::rc::autoreleasepool(|_| {
                        if let Some(window) = &raise
                            && !stopped()
                        {
                            sink.raise(window);
                        }
                        let mut writes = batch.into_iter().collect::<Vec<_>>();
                        writes.sort_by_key(|(_, write)| write.back_first());
                        let mut again = Vec::new();
                        for (key, mut write) in writes {
                            if stopped() {
                                break;
                            }
                            let limited = *lock(&write.size_limited);
                            let asked = Instant::now();
                            let unanswered = Self::write_until(&mut sink, &mut write, &stopped);
                            let took = asked.elapsed();
                            if took >= SLOW_WRITE {
                                debug!(pid, to = ?write.to, ms = took.as_millis(), "slow write");
                            }
                            if unanswered {
                                // An app may never apply a write it left
                                // unanswered, so it gets the frame once
                                // more, with any size it limited before.
                                *lock(&write.size_limited) = limited;
                                again.push((key, write, limited));
                            }
                        }
                        // The app's other windows in the batch go first:
                        // writing again at once held each of them for
                        // another timeout behind the app that was busy.
                        for (key, mut write, limited) in again {
                            if stopped() {
                                break;
                            }
                            // A newer frame for the window takes on this
                            // one's parts instead, starting from the last
                            // frame applied to the window.
                            if let Some(newer) = lock(&mailbox.queue).pending.get_mut(&key) {
                                newer.inherit_unanswered(
                                    write.from,
                                    write.rollback_from,
                                    write.position,
                                    write.size,
                                    write.move_first,
                                );
                                continue;
                            }
                            debug!(pid, to = ?write.to, "writing a frame again that the app left unanswered");
                            if Self::write_until(&mut sink, &mut write, &stopped) {
                                // The retry went unanswered too: restore the
                                // pre-write size limit and either merge into a
                                // newer write that arrived mid-retry or record
                                // it, so the window's next write is not skipped
                                // as already in place.
                                *lock(&write.size_limited) = limited;
                                let mut queue = lock(&mailbox.queue);
                                if let Some(newer) = queue.pending.get_mut(&key) {
                                    newer.inherit_unanswered(
                                        write.from,
                                        write.rollback_from,
                                        write.position,
                                        write.size,
                                        write.move_first,
                                    );
                                } else {
                                    lock(&self.unanswered).insert(key, UnansweredWrite::of(&write));
                                }
                            }
                        }
                    });
                    mailbox.land();
                    // Asked after the batch lands, so a wait on the writes
                    // never waits on a question as well.
                    for question in questions {
                        if stopped() {
                            break;
                        }
                        objc2::rc::autoreleasepool(|_| question());
                    }
                    drop(questions_guard);
                }
                Next::Finish => {
                    objc2::rc::autoreleasepool(|_| sink.finish());
                    mailbox.finished();
                }
                Next::Leave => {
                    if self.retire(pid, mailbox) {
                        debug!("window writer for pid {pid} exits after idling");
                        return;
                    }
                }
            }
        }
    }
}

impl<S: WriteSink> WindowWriters<S> {
    /// Each writer finishes its sink once no write has come for `settle`,
    /// and leaves once nothing has come for `idle` after that.
    pub fn new(
        idle: Duration,
        settle: Duration,
        open_sink: impl Fn(Option<Pid>) -> S + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                writers: Mutex::new(HashMap::new()),
                aborted: AtomicBool::new(false),
                open_sink: Box::new(open_sink),
                idle,
                settle,
                busy: Mutex::new(HashMap::new()),
                unanswered: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Whether [`Self::abort_and_finish`] has latched conflict shutdown for
    /// this pool.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.shared.is_aborted()
    }

    /// `pid`'s writer, started if none runs. `None` if no thread could
    /// start.
    fn writer(
        &self,
        writers: &mut HashMap<Pid, Arc<Mailbox<S::Window>>>,
        pid: Pid,
    ) -> Option<Arc<Mailbox<S::Window>>> {
        if let Some(mailbox) = writers.get(&pid) {
            return Some(mailbox.clone());
        }
        let mailbox = Arc::new(Mailbox::new());
        let shared = self.shared.clone();
        let thread_mailbox = mailbox.clone();
        let spawned = thread::Builder::new()
            .name(format!("window-writer-{pid}"))
            .spawn(move || shared.run(pid, &thread_mailbox));
        if let Err(err) = spawned {
            warn!("cannot start a window writer for pid {pid}, calling the app inline: {err}");
            return None;
        }
        writers.insert(pid, mailbox.clone());
        Some(mailbox)
    }

    /// Queues `write` for `pid`'s writer, merged into whatever was still
    /// queued for window `key`. Never waits on the app.
    pub fn push(&self, pid: Pid, key: WriteKey, mut write: PendingWrite<S::Window>) {
        let mut writers = lock(&self.shared.writers);
        if self.shared.is_aborted() {
            return;
        }
        let Some(mailbox) = self.writer(&mut writers, pid) else {
            drop(writers);
            self.write_inline(Some(pid), key, write);
            return;
        };
        let mut queue = lock(&mailbox.queue);
        self.take_on_unanswered(key, &mut write);
        match queue.pending.entry(key) {
            Entry::Occupied(mut queued) => queued.get_mut().merge(write),
            Entry::Vacant(slot) => {
                slot.insert(write);
            }
        }
        drop(queue);
        drop(writers);
        mailbox.work.notify_one();
    }

    /// Adds the parts of window `key`'s last write to `write`, if the app left
    /// that write unanswered.
    fn take_on_unanswered(&self, key: WriteKey, write: &mut PendingWrite<S::Window>) {
        if let Some(prev) = lock(&self.shared.unanswered).remove(&key) {
            write.inherit_unanswered(
                prev.from,
                prev.rollback_from,
                prev.position,
                prev.size,
                prev.move_first,
            );
        }
    }

    /// Queues a raise of `window` for `pid`'s writer, in place of a raise
    /// still queued. Never waits on the app.
    pub fn raise(&self, pid: Pid, window: S::Window) {
        let mut writers = lock(&self.shared.writers);
        if self.shared.is_aborted() {
            return;
        }
        let Some(mailbox) = self.writer(&mut writers, pid) else {
            drop(writers);
            self.raise_inline(Some(pid), &window);
            return;
        };
        lock(&mailbox.queue).raise = Some(window);
        drop(writers);
        mailbox.work.notify_one();
    }

    /// Asks `pid`'s app `question` on its writer, after the raise and writes
    /// queued for it so far, and returns the answer to come. Never waits on
    /// the app.
    pub fn ask<T: Send + 'static>(
        &self,
        pid: Pid,
        question: impl FnOnce() -> T + Send + 'static,
    ) -> Answer<T> {
        let mut writers = lock(&self.shared.writers);
        if self.shared.is_aborted() {
            return Answer::waiting();
        }
        let Some(mailbox) = self.writer(&mut writers, pid) else {
            drop(writers);
            return Answer::ready(question());
        };
        let answer = Answer::waiting();
        let given = Arc::downgrade(&answer.0);
        lock(&mailbox.queue).questions.push(Box::new(move || {
            // Skip the call when nobody is waiting for the answer anymore, so
            // superseded or timed-out questions never pile up behind a busy app.
            if given.upgrade().is_none() {
                return;
            }
            Answer::give(&given, question());
        }));
        drop(writers);
        mailbox.work.notify_one();
        answer
    }

    /// Waits up to [`ANSWER_WAIT`] for `pid`'s app to give `answer`, unless
    /// the app missed that wait within the last [`BUSY_FOR`]. Returns
    /// whether the app gave it.
    pub fn wait_briefly<T>(&self, pid: Pid, answer: &Answer<T>) -> bool {
        if self.shared.is_aborted() {
            return false;
        }
        let now = Instant::now();
        let busy = lock(&self.shared.busy)
            .get(&pid)
            .is_some_and(|until| now < *until);
        if busy {
            return lock(&answer.0.0).is_some();
        }
        let given = answer.wait(ANSWER_WAIT);
        if !given {
            trace!(pid, "app did not answer within {ANSWER_WAIT:?}");
            lock(&self.shared.busy).insert(pid, Instant::now() + BUSY_FOR);
        }
        given
    }

    /// Raises `window` on the calling thread.
    pub fn raise_inline(&self, pid: Option<Pid>, window: &S::Window) {
        if self.shared.is_aborted() {
            return;
        }
        let mut sink = (self.shared.open_sink)(pid);
        objc2::rc::autoreleasepool(|_| sink.raise(window));
    }

    /// Writes `write` for window `key` on the calling thread.
    fn write_inline(&self, pid: Option<Pid>, key: WriteKey, mut write: PendingWrite<S::Window>) {
        if self.shared.is_aborted() {
            return;
        }
        self.take_on_unanswered(key, &mut write);
        let mut sink = (self.shared.open_sink)(pid);
        objc2::rc::autoreleasepool(|_| {
            let limited = *lock(&write.size_limited);
            if Shared::write_until(&mut sink, &mut write, &|| self.shared.is_aborted()) {
                *lock(&write.size_limited) = limited;
                lock(&self.shared.unanswered).insert(key, UnansweredWrite::of(&write));
            }
            sink.finish();
        });
    }

    /// Whether a write to window `key` is queued or in flight.
    pub fn is_pending(&self, pid: Pid, key: WriteKey) -> bool {
        self.shared
            .mailbox(pid)
            .is_some_and(|mailbox| lock(&mailbox.queue).holds(key))
    }

    /// Waits up to `timeout` until no write to window `key` is queued or in
    /// flight. Returns whether that happened.
    pub fn wait_landed(&self, pid: Pid, key: WriteKey, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        self.shared
            .mailbox(pid)
            .is_none_or(|mailbox| mailbox.wait_until(deadline, |queue| !queue.holds(key)))
    }

    fn mailboxes(&self) -> Vec<Arc<Mailbox<S::Window>>> {
        lock(&self.shared.writers).values().cloned().collect()
    }

    /// Asks every writer whose pid is not in `keep_open` to finish its sink
    /// once queued work drains, without waiting.
    pub fn finish_sinks_except(&self, keep_open: &[Pid]) {
        let mailboxes = lock(&self.shared.writers)
            .iter()
            .filter(|(pid, _)| !keep_open.contains(pid))
            .map(|(_, mailbox)| mailbox.clone())
            .collect::<Vec<_>>();
        for mailbox in mailboxes {
            mailbox.finish_soon();
        }
    }

    /// Waits up to `timeout` until every writer's queued and in-flight frame
    /// writes and raises have landed, without waiting on Accessibility
    /// questions or finishing sinks. Returns whether that happened.
    pub fn wait_writes_landed(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        self.mailboxes()
            .iter()
            .all(|mailbox| mailbox.wait_until(deadline, Queue::writes_landed))
    }

    /// Waits up to `timeout` until every writer has written everything queued
    /// so far and finished its sink. Returns whether that happened.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mailboxes = self.mailboxes();
        for mailbox in &mailboxes {
            mailbox.finish_soon();
        }
        mailboxes
            .iter()
            .all(|mailbox| mailbox.wait_until(deadline, Queue::is_finished))
    }

    /// Drops every frame write, raise, and question asked for so far, but for an
    /// AX call that an app has already. The writers then take new ones.
    pub fn cancel(&self) {
        for mailbox in self.mailboxes() {
            mailbox.cancel();
        }
    }

    /// Latches shutdown for the pool, discards queued frame writes, raises,
    /// and questions on every existing writer, rejects new writers and inline
    /// fallbacks, waits for any in-flight AX call to return, and finishes
    /// every active sink within `timeout` so apps recover
    /// `AXEnhancedUserInterface` without receiving queued placements.
    pub fn abort_and_finish(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mailboxes = {
            let writers = lock(&self.shared.writers);
            self.shared.aborted.store(true, Ordering::Release);
            writers.values().cloned().collect::<Vec<_>>()
        };
        for mailbox in &mailboxes {
            mailbox.discard_and_finish();
        }
        if timeout.is_zero() {
            return mailboxes
                .iter()
                .all(|mailbox| lock(&mailbox.queue).is_finished());
        }
        mailboxes
            .iter()
            .all(|mailbox| mailbox.wait_until(deadline, Queue::is_finished))
    }

    /// How many writer threads are running.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn writers(&self) -> usize {
        lock(&self.shared.writers).len()
    }
}

/// State of an origin or size write sent to an app whose arrival has not yet
/// been read back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unseen<T> {
    /// A single delivered write `T` may still be queued inside an async app.
    Known(T),
    /// Earlier queued or unanswered writes left the app's state ambiguous while
    /// `T` remembers the last known delivered value for rollback. Cleared only
    /// when ECS explicitly adopts an external frame.
    Ambiguous(T),
}

impl<T: Copy + PartialEq> Unseen<T> {
    fn matches(unseen: Option<Self>, target: T) -> bool {
        match unseen {
            None => true,
            Some(Self::Known(asked)) => asked == target,
            Some(Self::Ambiguous(_)) => false,
        }
    }

    fn value(unseen: Option<Self>) -> Option<T> {
        unseen.map(|u| match u {
            Self::Known(value) | Self::Ambiguous(value) => value,
        })
    }

    fn observe(slot: &mut Option<Self>, observed: T, unanswered: Option<T>) {
        if let Some(from) = unanswered {
            *slot = Some(Self::Ambiguous(from));
        } else if *slot == Some(Self::Known(observed)) {
            *slot = None;
        }
    }
}

/// The engine's side of one window's writes: the frame it last asked for,
/// and the writers that carry it to the app.
pub struct FrameWrites<S: WriteSink> {
    writers: Arc<WindowWriters<S>>,
    key: WriteKey,
    frame: IRect,
    /// Last origin/size written to the app that a read has not yet observed.
    /// If a read sees an older frame before an asynchronous app applies the
    /// write, a later request back to that older frame must still be sent so
    /// it lands after the delayed write.
    unseen_origin: Option<Unseen<Origin>>,
    unseen_size: Option<Unseen<Size>>,
    size_limited: Arc<Mutex<Option<Size>>>,
    /// A read [`Self::poll_frame`] asked the app's writer for. Dropped on any
    /// newer write or fresh notification so the writer skips superseded reads.
    asked: Option<Answer<Result<IRect>>>,
}

impl<S: WriteSink> fmt::Debug for FrameWrites<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameWrites")
            .field("key", &self.key)
            .field("frame", &self.frame)
            .finish_non_exhaustive()
    }
}

impl<S: WriteSink> Drop for FrameWrites<S> {
    fn drop(&mut self) {
        lock(&self.writers.shared.unanswered).remove(&self.key);
    }
}

impl<S: WriteSink> FrameWrites<S> {
    pub fn new(writers: Arc<WindowWriters<S>>) -> Self {
        Self {
            writers,
            key: WriteKey::next(),
            frame: IRect::default(),
            unseen_origin: None,
            unseen_size: None,
            size_limited: Arc::default(),
            asked: None,
        }
    }

    /// Starts from `frame` rather than from the first read.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn starting_at(mut self, frame: IRect) -> Self {
        self.frame = frame;
        self
    }

    /// The frame last asked for or read back, rolled back to the last applied
    /// frame if the previous write and its retry went unanswered.
    pub fn frame(&self) -> IRect {
        lock(&self.writers.shared.unanswered)
            .get(&self.key)
            .map_or(self.frame, |prev| prev.rollback_from)
    }

    /// Whether the app left the last write unanswered. It may have applied any
    /// part of it, so the window can be at neither the frame before that write
    /// nor the one it asked for, and no request is already in place.
    fn unanswered(&self) -> bool {
        lock(&self.writers.shared.unanswered).contains_key(&self.key)
    }

    /// Takes `frame` as the frame last asked for, after an external read
    /// observed it, and clears any remembered size limit from an earlier write.
    /// Any unseen write whose origin or size has not yet appeared stays
    /// pending so a later revert back to `frame` still supersedes it. If the
    /// latest write went unanswered on an axis, mark that axis `Ambiguous`
    /// until a newer write supersedes it or ECS explicitly adopts, since the
    /// unanswered write may still have a partial or staging move queued.
    pub fn track(&mut self, frame: IRect) {
        self.frame = frame;
        let unanswered = lock(&self.writers.shared.unanswered).remove(&self.key);
        Unseen::observe(
            &mut self.unseen_origin,
            frame.min,
            unanswered
                .filter(|prev| prev.position)
                .map(|prev| prev.rollback_from.min),
        );
        Unseen::observe(
            &mut self.unseen_size,
            frame.size(),
            unanswered
                .filter(|prev| prev.size)
                .map(|prev| prev.rollback_from.size()),
        );
        *lock(&self.size_limited) = None;
    }

    /// Rebases tracked coordinates after the window's padding/fill margins
    /// change without moving the shown frame on screen.
    pub fn rebase(&mut self, origin_delta: Origin, size_delta: Size) {
        let shift = |rect: IRect| {
            let min = rect.min + origin_delta;
            let size = (rect.size() + size_delta).max(Size::ZERO);
            IRect::from_corners(min, min + size)
        };
        self.frame = shift(self.frame);
        if let Some(Unseen::Known(origin) | Unseen::Ambiguous(origin)) = &mut self.unseen_origin {
            *origin += origin_delta;
        }
        if let Some(Unseen::Known(size) | Unseen::Ambiguous(size)) = &mut self.unseen_size {
            *size = (*size + size_delta).max(Size::ZERO);
        }
        if let Some(prev) = lock(&self.writers.shared.unanswered).get_mut(&self.key) {
            prev.from = shift(prev.from);
            prev.rollback_from = shift(prev.rollback_from);
        }
        *lock(&self.size_limited) = None;
    }

    /// Clears any unseen origin write once ECS adopts the OS-reported origin,
    /// so `commit_window_frame` does not echo an AX position write back during
    /// drags or app-initiated moves.
    pub fn adopt_origin(&mut self) {
        self.unseen_origin = None;
    }

    /// Clears any unseen size write once ECS adopts the OS-reported size, so
    /// `commit_window_frame` does not echo an AX size write back during edge
    /// resizes or app-initiated resizes.
    pub fn adopt_size(&mut self) {
        self.unseen_size = None;
    }

    pub fn reposition(
        &mut self,
        pid: Option<Pid>,
        window: impl FnOnce() -> S::Window,
        origin: Origin,
    ) {
        if self.frame.min == origin
            && Unseen::matches(self.unseen_origin, origin)
            && !self.unanswered()
        {
            trace!("already in position.");
            return;
        }
        let to = IRect::from_corners(origin, origin + self.frame.size());
        self.request(pid, window(), to, true, false, false);
    }

    pub fn resize(&mut self, pid: Option<Pid>, window: impl FnOnce() -> S::Window, size: Size) {
        if self.frame.size() == size
            && Unseen::matches(self.unseen_size, size)
            && !self.unanswered()
        {
            trace!("already correct size.");
            return;
        }
        let to = IRect::from_corners(self.frame.min, self.frame.min + size);
        self.request(pid, window(), to, false, true, false);
    }

    /// Moves and resizes in one write, in the order [`apply`] describes.
    pub fn place(&mut self, pid: Option<Pid>, window: impl FnOnce() -> S::Window, frame: IRect) {
        let position =
            self.frame.min != frame.min || !Unseen::matches(self.unseen_origin, frame.min);
        let size =
            self.frame.size() != frame.size() || !Unseen::matches(self.unseen_size, frame.size());
        if !position && !size && !self.unanswered() {
            trace!("already in place.");
            return;
        }
        self.request(pid, window(), frame, position, size, false);
    }

    /// [`Self::place`] for a frame that lands under a picture cover: the
    /// window moves before it sizes, so it is laid out once.
    pub fn place_moved_first(
        &mut self,
        pid: Option<Pid>,
        window: impl FnOnce() -> S::Window,
        frame: IRect,
    ) {
        let position =
            self.frame.min != frame.min || !Unseen::matches(self.unseen_origin, frame.min);
        let size =
            self.frame.size() != frame.size() || !Unseen::matches(self.unseen_size, frame.size());
        if !position && !size && !self.unanswered() {
            trace!("already in place.");
            return;
        }
        self.request(pid, window(), frame, position, size, true);
    }

    fn request(
        &mut self,
        pid: Option<Pid>,
        window: S::Window,
        to: IRect,
        position: bool,
        size: bool,
        move_first: bool,
    ) {
        let had_unanswered = self.unanswered();
        let rollback_origin = Unseen::value(self.unseen_origin).unwrap_or(self.frame.min);
        let rollback_size = Unseen::value(self.unseen_size).unwrap_or_else(|| self.frame.size());
        let write = PendingWrite {
            window,
            from: self.frame,
            rollback_from: IRect::from_corners(rollback_origin, rollback_origin + rollback_size),
            to,
            position,
            size,
            size_limited: self.size_limited.clone(),
            move_first,
        };
        self.frame = to;
        if position {
            self.unseen_origin = Some(
                if !had_unanswered && Unseen::matches(self.unseen_origin, to.min) {
                    Unseen::Known(to.min)
                } else {
                    Unseen::Ambiguous(to.min)
                },
            );
        }
        if size {
            self.unseen_size = Some(
                if !had_unanswered && Unseen::matches(self.unseen_size, to.size()) {
                    Unseen::Known(to.size())
                } else {
                    Unseen::Ambiguous(to.size())
                },
            );
        }
        // Drop any pending read now so the writer skips it before the new write.
        self.asked = None;
        match pid {
            Some(pid) => self.writers.push(pid, self.key, write),
            // No app to queue behind: write it here.
            None => self.writers.write_inline(None, self.key, write),
        }
    }

    /// Raises the window on `pid`'s writer, so a slow app holds up neither
    /// the engine frame nor any other app.
    pub fn raise(&self, pid: Option<Pid>, window: S::Window) {
        match pid {
            Some(pid) => self.writers.raise(pid, window),
            None => self.writers.raise_inline(None, &window),
        }
    }

    /// Whether a move or resize the engine asked for has yet to reach the
    /// window.
    pub fn write_pending(&self, pid: Option<Pid>) -> bool {
        pid.is_some_and(|pid| self.writers.is_pending(pid, self.key))
    }

    fn accept_read(&mut self, result: Result<IRect>) -> Result<IRect> {
        result.inspect(|&frame| self.track(frame))
    }

    /// Reads the window's frame with `read`, after waiting up to
    /// [`LANDING_TIMEOUT`] for the engine's own writes to it to land.
    ///
    /// # Errors
    ///
    /// Fails if `read` fails, or if the writes did not land in time.
    pub fn update_frame(
        &mut self,
        pid: Option<Pid>,
        read: impl FnOnce() -> Result<IRect>,
    ) -> Result<IRect> {
        if let Some(pid) = pid
            && !self.writers.wait_landed(pid, self.key, LANDING_TIMEOUT)
        {
            return Err(Error::Generic(
                "the window's app has not applied the last move yet".to_string(),
            ));
        }
        self.track(read()?);
        // A read asked for earlier may answer with an older frame.
        self.asked = None;
        Ok(self.frame)
    }

    /// Reads the window's frame with `read` on `pid`'s writer, after the
    /// engine's own writes to it, waiting at most [`ANSWER_WAIT`] on the app.
    /// An app that answers by then is read at once. Otherwise this returns
    /// `Pending`, and a later call returns the frame once the app answered.
    /// `fresh` says the app reported a move or resize since the last call,
    /// so a read asked before then is asked again: it may have been answered
    /// before that change. A read that a newer write may have overtaken is
    /// asked again too, so the frame read is never older than the frame the
    /// engine last asked for. With no app to ask, reads at once.
    ///
    /// # Errors
    ///
    /// The ready result fails if `read` failed.
    pub fn poll_frame(
        &mut self,
        pid: Option<Pid>,
        fresh: bool,
        read: impl FnOnce() -> Result<IRect> + Send + 'static,
    ) -> Poll<Result<IRect>> {
        let Some(pid) = pid else {
            return Poll::Ready(self.accept_read(read()));
        };
        if fresh {
            self.asked = None;
        }
        if let Some(answer) = &self.asked {
            let Some(result) = answer.take() else {
                return Poll::Pending;
            };
            self.asked = None;
            return Poll::Ready(self.accept_read(result));
        }
        let answer = self.writers.ask(pid, read);
        if self.writers.wait_briefly(pid, &answer)
            && let Some(result) = answer.take()
        {
            return Poll::Ready(self.accept_read(result));
        }
        self.asked = Some(answer);
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Op {
        Position(Origin),
        Size(Size),
    }

    /// A window whose app limits each size it is given, and records each
    /// write.
    struct Constrained<F> {
        frame: IRect,
        constrain: F,
        ops: Vec<Op>,
    }

    impl<F: Fn(IRect, Size) -> Size + Send + 'static> WriteSink for Constrained<F> {
        type Window = ();

        fn set_position(&mut self, (): &(), origin: Origin) {
            self.ops.push(Op::Position(origin));
            self.frame = IRect::from_corners(origin, origin + self.frame.size());
        }

        fn set_size(&mut self, (): &(), size: Size) {
            self.ops.push(Op::Size(size));
            let size = (self.constrain)(self.frame, size);
            self.frame.max = self.frame.min + size;
        }

        fn read_frame(&mut self, (): &()) -> Option<IRect> {
            Some(self.frame)
        }

        fn raise(&mut self, _window: &()) {}

        fn finish(&mut self) {}
    }

    fn place(
        from: IRect,
        to: IRect,
        constrain: impl Fn(IRect, Size) -> Size + Send + 'static,
    ) -> (IRect, Vec<Op>) {
        let mut app = Constrained {
            frame: from,
            constrain,
            ops: Vec::new(),
        };
        apply(
            &mut app,
            &PendingWrite {
                window: (),
                from,
                rollback_from: from,
                to,
                position: true,
                size: true,
                size_limited: Arc::default(),
                move_first: false,
            },
        );
        (app.frame, app.ops)
    }

    /// An app that limits a height by where the window sits gets the size
    /// again once the window has moved.
    #[test]
    fn a_combined_write_sets_the_size_again_after_the_move_when_the_app_limited_it() {
        let target = IRect::new(640, 30, 1280, 1440);
        let (frame, ops) = place(
            IRect::new(640, 735, 1280, 1440),
            target,
            |frame, mut size| {
                size.y = size.y.min(1440 - frame.min.y);
                size
            },
        );
        assert_eq!(frame, target);
        assert_eq!(
            ops,
            vec![
                Op::Size(target.size()),
                Op::Position(target.min),
                Op::Size(target.size()),
            ]
        );
    }

    /// An app that takes the size at once is not asked a second time.
    #[test]
    fn a_combined_write_sets_the_size_before_the_position() {
        let target = IRect::new(100, 50, 600, 450);
        let (frame, ops) = place(IRect::new(0, 0, 400, 400), target, |_, size| size);
        assert_eq!(frame, target);
        assert_eq!(ops, vec![Op::Size(target.size()), Op::Position(target.min)]);
    }

    /// A column that narrows about its center moves before it shrinks, so
    /// the app shows its right edge no further left than where it lands,
    /// rather than leaving the desktop showing beside the column on its
    /// right until the move follows (miri#308).
    #[test]
    fn a_combined_write_that_narrows_moves_before_the_size() {
        let target = IRect::new(300, 50, 800, 450);
        let (frame, ops) = place(IRect::new(100, 50, 1100, 450), target, |_, size| size);
        assert_eq!(frame, target);
        assert_eq!(ops, vec![Op::Position(target.min), Op::Size(target.size())]);
    }

    /// The app limited the window to 400 points, though the engine asked
    /// for 1000. A write of 800 points grows the window, so it sets the
    /// size first like any other growth, rather than moving first as a
    /// narrowing does.
    #[test]
    fn a_write_that_grows_a_limited_window_sets_the_size_first() {
        fn takes_any(_: IRect, size: Size) -> Size {
            size
        }
        let target = IRect::new(300, 50, 1100, 450);
        let mut app = Constrained {
            frame: IRect::new(100, 50, 500, 450),
            constrain: takes_any as fn(IRect, Size) -> Size,
            ops: Vec::new(),
        };
        Shared::write(
            &mut app,
            &mut PendingWrite {
                window: (),
                from: IRect::new(100, 50, 1100, 450),
                rollback_from: IRect::new(100, 50, 1100, 450),
                to: target,
                position: true,
                size: true,
                size_limited: Arc::new(Mutex::new(Some(Size::new(400, 400)))),
                move_first: false,
            },
        );
        assert_eq!(app.frame, target);
        assert_eq!(app.ops.first(), Some(&Op::Size(target.size())));
    }

    #[test]
    fn a_combined_write_shrinks_a_full_height_window_into_a_lower_slot() {
        let target = IRect::new(640, 735, 1280, 1440);
        let (frame, _) = place(
            IRect::new(640, 30, 1280, 1440),
            target,
            |frame, mut size| {
                if frame.max.y > 1440 && size.y < frame.height() {
                    size.y = size.y.max(775);
                }
                size
            },
        );
        assert_eq!(frame, target);
    }

    #[test]
    fn a_combined_write_shrinks_height_and_grows_width_across_opposing_limits() {
        let target = IRect::new(1280, 735, 2560, 1440);
        let (frame, _) = place(
            IRect::new(1920, 30, 2560, 1440),
            target,
            |frame, mut size| {
                size.x = size.x.min(2560 - frame.min.x);
                if frame.max.y > 1440 && size.y < frame.height() {
                    size.y = size.y.max(775);
                }
                size
            },
        );
        assert_eq!(frame, target);
    }

    /// A window that cannot take a wider size in one step is staged
    /// offscreen until it does, then put back where it was.
    #[test]
    fn a_resize_the_app_only_partly_applies_is_staged_offscreen() {
        struct Partial {
            reads: Mutex<Vec<IRect>>,
            ops: Vec<Op>,
        }
        impl WriteSink for Partial {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                self.ops.push(Op::Position(origin));
            }
            fn set_size(&mut self, (): &(), size: Size) {
                self.ops.push(Op::Size(size));
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                let mut reads = self.reads.lock().unwrap();
                (!reads.is_empty()).then(|| reads.remove(0))
            }
            fn raise(&mut self, _window: &()) {}

            fn finish(&mut self) {}
        }

        let mut app = Partial {
            reads: Mutex::new(vec![
                IRect::new(-400, 40, 2416, 640),
                IRect::new(-2056, 40, 2016, 640),
                IRect::new(-2096, 40, 2016, 640),
            ]),
            ops: Vec::new(),
        };
        apply(
            &mut app,
            &PendingWrite {
                window: (),
                from: IRect::new(-400, 40, 400, 640),
                rollback_from: IRect::new(-400, 40, 400, 640),
                to: IRect::new(-400, 40, 3712, 640),
                position: false,
                size: true,
                size_limited: Arc::default(),
                move_first: false,
            },
        );

        let size = Size::new(4112, 600);
        assert_eq!(
            app.ops,
            vec![
                Op::Size(size),
                Op::Position(Origin::new(-1696, 40)),
                Op::Size(size),
                Op::Position(Origin::new(-2096, 40)),
                Op::Size(size),
                Op::Position(Origin::new(-400, 40)),
            ]
        );
    }

    /// An app that answers each frame read from a script, and records each
    /// write.
    struct Scripted {
        reads: Vec<IRect>,
        ops: Vec<Op>,
    }

    impl WriteSink for Scripted {
        type Window = ();
        fn set_position(&mut self, (): &(), origin: Origin) {
            self.ops.push(Op::Position(origin));
        }
        fn set_size(&mut self, (): &(), size: Size) {
            self.ops.push(Op::Size(size));
        }
        fn read_frame(&mut self, (): &()) -> Option<IRect> {
            (!self.reads.is_empty()).then(|| self.reads.remove(0))
        }
        fn raise(&mut self, _window: &()) {}
        fn finish(&mut self) {}
    }

    /// A maximize: the window grows from 646 to 1912 points and moves left
    /// to the display's edge. The app takes only part of the width where the
    /// window sits, so the size is staged where the rest fits.
    fn maximize(reads: Vec<IRect>, to: IRect) -> Vec<Op> {
        let mut app = Scripted {
            reads,
            ops: Vec::new(),
        };
        apply(
            &mut app,
            &PendingWrite {
                window: (),
                from: IRect::new(1311, -1046, 1957, -4),
                rollback_from: IRect::new(1311, -1046, 1957, -4),
                to,
                position: true,
                size: true,
                size_limited: Arc::default(),
                move_first: false,
            },
        );
        app.ops
    }

    /// A staged maximize that the staging already left at its target is not
    /// moved again. Moving it back to where it was, then to the target, made
    /// a busy browser hold the writer for 400 ms while it drew at the new
    /// size, and the cover over the maximize waited on that write.
    #[test]
    fn a_staged_maximize_that_lands_on_its_target_is_not_moved_again() {
        let target = IRect::new(45, -1046, 1957, -4);
        let ops = maximize(
            vec![IRect::new(67, -1046, 1957, -4), target, target],
            target,
        );
        assert_eq!(
            ops,
            vec![
                Op::Size(target.size()),
                Op::Position(target.min),
                Op::Size(target.size()),
            ]
        );
    }

    /// A maximize under a picture cover moves the window to its target and
    /// sizes it there once. Sized first where it sat, past the display's
    /// edge, a browser was limited there and laid out again after the move,
    /// and the cover waited on both.
    #[test]
    fn a_covered_maximize_moves_then_sizes_once() {
        let target = IRect::new(45, -1046, 1957, -4);
        let mut app = Scripted {
            reads: vec![target],
            ops: Vec::new(),
        };
        apply(
            &mut app,
            &PendingWrite {
                window: (),
                from: IRect::new(1311, -1046, 1957, -4),
                rollback_from: IRect::new(1311, -1046, 1957, -4),
                to: target,
                position: true,
                size: true,
                size_limited: Arc::default(),
                move_first: true,
            },
        );
        assert_eq!(
            app.ops,
            vec![Op::Position(target.min), Op::Size(target.size())]
        );
    }

    /// A staged maximize that the staging left short of its target goes
    /// straight there, not back where the window was first.
    #[test]
    fn a_staged_maximize_goes_straight_to_its_target() {
        let target = IRect::new(100, -1046, 2012, -4);
        let staged = IRect::new(45, -1046, 1957, -4);
        let ops = maximize(
            vec![IRect::new(67, -1046, 1957, -4), staged, staged],
            target,
        );
        assert_eq!(
            ops,
            vec![
                Op::Size(target.size()),
                Op::Position(staged.min),
                Op::Size(target.size()),
                Op::Position(target.min),
            ]
        );
    }

    /// An app whose limits a later write can lift: the height it allows
    /// depends on how far the window sits above the display's bottom edge.
    struct Shelf(Arc<Mutex<(IRect, Vec<Op>)>>);

    impl WriteSink for Shelf {
        type Window = ();
        fn set_position(&mut self, (): &(), origin: Origin) {
            let mut app = self.0.lock().unwrap();
            app.1.push(Op::Position(origin));
            app.0 = IRect::from_corners(origin, origin + app.0.size());
        }
        fn set_size(&mut self, (): &(), mut size: Size) {
            let mut app = self.0.lock().unwrap();
            app.1.push(Op::Size(size));
            size.y = size.y.min(1440 - app.0.min.y);
            app.0.max = app.0.min + size;
        }
        fn read_frame(&mut self, (): &()) -> Option<IRect> {
            Some(self.0.lock().unwrap().0)
        }
        fn raise(&mut self, _window: &()) {}

        fn finish(&mut self) {}
    }

    /// A window animates up from a low slot to full height. The app limits
    /// the first frame's height because the window is still low. Later
    /// frames ask for the same size at higher positions, and the window
    /// must still reach full height.
    #[test]
    fn a_size_the_app_limited_is_written_again_with_the_next_move() {
        let start = IRect::new(640, 735, 1280, 1440);
        let app = Arc::new(Mutex::new((start, Vec::new())));
        let sink = app.clone();
        let writers = Arc::new(WindowWriters::new(
            Duration::from_secs(1),
            Duration::ZERO,
            move |_| Shelf(sink.clone()),
        ));
        let mut window = FrameWrites::new(writers.clone()).starting_at(start);
        for y in [500, 250, 30] {
            window.place(Some(1), || (), IRect::new(640, y, 1280, y + 1410));
            assert!(writers.flush(Duration::from_secs(1)));
        }
        let app = app.lock().unwrap();
        assert_eq!(app.0, IRect::new(640, 30, 1280, 1440));
        // The app limited the size at the old position, so a retry asks for
        // it once, after the move.
        assert_eq!(
            app.1[3..],
            [
                Op::Position(Origin::new(640, 250)),
                Op::Size(Size::new(640, 1410)),
                Op::Position(Origin::new(640, 30)),
                Op::Size(Size::new(640, 1410)),
            ]
        );
    }

    #[test]
    fn stages_partially_applied_width_growth() {
        let previous = IRect::new(-400, 40, 400, 640);
        let actual = IRect::new(-400, 40, 2416, 640);

        assert_eq!(
            resize_staging_origin(previous, actual, 4112),
            Some(Origin::new(-1696, 40))
        );

        let nearly_complete = IRect::new(-2056, 40, 2016, 640);
        assert_eq!(
            resize_staging_origin(actual, nearly_complete, 4112),
            Some(Origin::new(-2096, 40))
        );
    }

    #[test]
    fn does_not_stage_fixed_size_or_completed_resizes() {
        let fixed = IRect::new(0, 40, 230, 448);
        assert_eq!(resize_staging_origin(fixed, fixed, 4112), None);

        let previous = IRect::new(0, 40, 800, 640);
        let completed = IRect::new(0, 40, 4112, 640);
        assert_eq!(resize_staging_origin(previous, completed, 4112), None);
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests wait on async writer thread delivery"
)]
mod writer_tests {
    use super::*;
    use crate::test_support::{prop_multiplier, prop_seed};
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Condvar, Mutex};
    use std::thread;
    use std::time::Instant;

    /// Longer than any test holds an app, so a hold never ends by itself
    /// while a test still expects it, yet short enough that a writer which
    /// waits on the caller's thread fails the test instead of hanging it.
    const HOLD_LIMIT: Duration = Duration::from_secs(1);
    const SECOND: Duration = Duration::from_secs(1);
    /// Longer than any test runs, so only a flush finishes an app.
    const SETTLE: Duration = Duration::from_secs(10);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Op {
        Position(u32, Origin),
        Size(u32, Size),
        Raise(u32),
        Finish,
    }

    /// What every fake app recorded, and a switch that makes an app hang
    /// inside its next write until the test lets it go.
    struct Probe {
        log: Mutex<HashMap<Pid, Vec<Op>>>,
        held: Mutex<HashSet<Pid>>,
        released: Condvar,
        entered: Mutex<Sender<Pid>>,
        opened: AtomicUsize,
        /// How many of the next writes an app leaves unanswered and loses.
        unanswered: AtomicUsize,
    }

    impl Probe {
        fn new() -> (Arc<Self>, Receiver<Pid>) {
            let (entered, receiver) = channel();
            let probe = Arc::new(Self {
                log: Mutex::new(HashMap::new()),
                held: Mutex::new(HashSet::new()),
                released: Condvar::new(),
                entered: Mutex::new(entered),
                opened: AtomicUsize::new(0),
                unanswered: AtomicUsize::new(0),
            });
            (probe, receiver)
        }

        fn hold(&self, pid: Pid) {
            self.held.lock().unwrap().insert(pid);
        }

        fn release(&self, pid: Pid) {
            self.held.lock().unwrap().remove(&pid);
            self.released.notify_all();
        }

        fn log(&self, pid: Pid) -> Vec<Op> {
            self.log
                .lock()
                .unwrap()
                .get(&pid)
                .cloned()
                .unwrap_or_default()
        }

        fn record(&self, pid: Pid, op: Op) {
            self.log.lock().unwrap().entry(pid).or_default().push(op);
        }

        fn hang_if_held(&self, pid: Pid) {
            let held = self.held.lock().unwrap();
            if !held.contains(&pid) {
                return;
            }
            let _ = self.entered.lock().unwrap().send(pid);
            let _ = self
                .released
                .wait_timeout_while(held, HOLD_LIMIT, |held| held.contains(&pid))
                .unwrap();
        }
    }

    struct FakeApp {
        pid: Pid,
        probe: Arc<Probe>,
        unanswered: bool,
    }

    impl FakeApp {
        /// Whether the app leaves this write unanswered and loses it.
        fn loses(&mut self) -> bool {
            let lost = self
                .probe
                .unanswered
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
            self.unanswered |= lost;
            lost
        }
    }

    impl WriteSink for FakeApp {
        type Window = u32;

        fn set_position(&mut self, window: &u32, origin: Origin) {
            self.probe.hang_if_held(self.pid);
            if !self.loses() {
                self.probe.record(self.pid, Op::Position(*window, origin));
            }
        }

        fn set_size(&mut self, window: &u32, size: Size) {
            self.probe.hang_if_held(self.pid);
            if !self.loses() {
                self.probe.record(self.pid, Op::Size(*window, size));
            }
        }

        fn read_frame(&mut self, _window: &u32) -> Option<IRect> {
            None
        }

        fn raise(&mut self, window: &u32) {
            self.probe.hang_if_held(self.pid);
            self.probe.record(self.pid, Op::Raise(*window));
        }

        fn take_unanswered(&mut self) -> bool {
            std::mem::take(&mut self.unanswered)
        }

        fn finish(&mut self) {
            self.probe.record(self.pid, Op::Finish);
        }
    }

    fn writers(probe: &Arc<Probe>, idle: Duration, settle: Duration) -> WindowWriters<FakeApp> {
        let probe = probe.clone();
        WindowWriters::new(idle, settle, move |pid| {
            probe.opened.fetch_add(1, Ordering::SeqCst);
            FakeApp {
                pid: pid.unwrap_or_default(),
                probe: probe.clone(),
                unanswered: false,
            }
        })
    }

    /// One key per fake window, so tests can name windows by number.
    fn key(window: u32) -> WriteKey {
        static KEYS: Mutex<Vec<WriteKey>> = Mutex::new(Vec::new());
        let mut keys = KEYS.lock().unwrap();
        while keys.len() <= window as usize {
            keys.push(WriteKey::next());
        }
        keys[window as usize]
    }

    fn moved(window: u32, x: i32) -> PendingWrite<u32> {
        let from = IRect::new(0, 0, 100, 100);
        PendingWrite {
            window,
            from,
            rollback_from: from,
            to: IRect::new(x, 0, x + 100, 100),
            position: true,
            size: false,
            size_limited: Arc::default(),
            move_first: false,
        }
    }

    fn slid(window: u32, from_x: i32, to_x: i32) -> PendingWrite<u32> {
        let from = IRect::new(from_x, 0, from_x + 300, 100);
        PendingWrite {
            window,
            from,
            rollback_from: from,
            to: IRect::new(to_x, 0, to_x + 300, 100),
            position: true,
            size: false,
            size_limited: Arc::default(),
            move_first: false,
        }
    }

    fn resized(window: u32, frame: IRect) -> PendingWrite<u32> {
        let from = IRect::new(0, 0, 100, 100);
        PendingWrite {
            window,
            from,
            rollback_from: from,
            to: frame,
            position: false,
            size: true,
            size_limited: Arc::default(),
            move_first: false,
        }
    }

    /// A busy app can leave a write unanswered and never apply it. With no
    /// newer frame for the window, the writer sends the frame once more, so
    /// the window does not stay where it was.
    #[test]
    fn a_write_the_app_left_unanswered_is_sent_again() {
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.unanswered.store(1, Ordering::SeqCst);
        writers.push(1, key(7), moved(7, 10));
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![Op::Position(7, Origin::new(10, 0)), Op::Finish]
        );
    }

    /// A newer frame queued while the app left a move unanswered writes
    /// the move too, even when the newer frame only resizes.
    #[test]
    fn a_newer_resize_takes_on_the_move_the_app_left_unanswered() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(7), moved(7, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        probe.unanswered.store(1, Ordering::SeqCst);
        writers.push(1, key(7), resized(7, IRect::new(10, 0, 110, 200)));
        probe.release(1);
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Size(7, Size::new(100, 200)),
                Op::Position(7, Origin::new(10, 0)),
                Op::Finish,
            ]
        );
    }

    #[test]
    fn a_newer_resize_keeps_move_first_from_an_unanswered_write() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        let mut first = moved(7, 10);
        first.move_first = true;
        writers.push(1, key(7), first);
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        probe.unanswered.store(1, Ordering::SeqCst);
        writers.push(1, key(7), resized(7, IRect::new(10, 0, 110, 200)));
        probe.release(1);
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(7, Origin::new(10, 0)),
                Op::Size(7, Size::new(100, 200)),
                Op::Finish,
            ]
        );
    }

    /// A move asks again for a size the app limited before. When the app
    /// leaves both unanswered, the second try asks for the size too.
    #[test]
    fn a_limited_size_the_app_left_unanswered_is_asked_for_again() {
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        let write = moved(7, 10);
        *write.size_limited.lock().unwrap() = Some(Size::new(100, 80));
        probe.unanswered.store(2, Ordering::SeqCst);
        writers.push(1, key(7), write);
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(7, Origin::new(10, 0)),
                Op::Size(7, Size::new(100, 100)),
                Op::Finish,
            ]
        );
    }

    #[test]
    fn a_push_does_not_wait_for_a_hung_app() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(7), moved(7, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        let started = Instant::now();
        writers.push(1, key(7), moved(7, 20));
        let push_took = started.elapsed();

        assert!(
            push_took < Duration::from_millis(50),
            "the push took {push_took:?}"
        );
        assert!(writers.is_pending(1, key(7)));
        assert!(!writers.wait_landed(1, key(7), Duration::from_millis(20)));
        assert_eq!(probe.log(1), vec![]);

        probe.release(1);
        assert!(writers.wait_landed(1, key(7), SECOND));
        assert!(!writers.is_pending(1, key(7)));
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(7, Origin::new(10, 0)),
                Op::Position(7, Origin::new(20, 0)),
                Op::Finish,
            ]
        );
    }

    /// Raising a window is a call its app serves on its main thread, and a
    /// busy app answers it late. The caller never waits for it, a newer raise
    /// replaces one still queued, and a raise alone does not finish the app.
    #[test]
    fn a_raise_does_not_wait_for_a_hung_app() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.raise(1, 7);
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        writers.raise(1, 8);
        let started = Instant::now();
        writers.raise(1, 9);
        let raise_took = started.elapsed();

        assert!(
            raise_took < Duration::from_millis(50),
            "the raise took {raise_took:?}"
        );
        assert_eq!(probe.log(1), vec![]);
        assert!(!writers.flush(Duration::from_millis(20)));

        probe.release(1);
        assert!(writers.flush(SECOND));
        assert_eq!(probe.log(1), vec![Op::Raise(7), Op::Raise(9)]);
    }

    /// A raise reaches the app before any write queued after it.
    #[test]
    fn a_raise_runs_before_the_writes_queued_after_it() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(8), moved(8, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        writers.raise(1, 7);
        writers.push(1, key(8), moved(8, 20));

        probe.release(1);
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(8, Origin::new(10, 0)),
                Op::Raise(7),
                Op::Position(8, Origin::new(20, 0)),
                Op::Finish,
            ]
        );
    }

    #[test]
    fn a_hung_app_does_not_hold_up_another_app() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(7), moved(7, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        // Start the other app's writer outside the timed part.
        writers.push(2, key(8), moved(8, 40));
        assert!(writers.wait_landed(2, key(8), SECOND));

        let started = Instant::now();
        writers.push(2, key(8), moved(8, 50));
        assert!(writers.wait_landed(2, key(8), SECOND));
        let landed_after = started.elapsed();

        assert!(
            landed_after < Duration::from_millis(100),
            "the other app's write landed after {landed_after:?}"
        );
        assert_eq!(
            probe.log(2),
            vec![
                Op::Position(8, Origin::new(40, 0)),
                Op::Position(8, Origin::new(50, 0)),
            ]
        );
        assert_eq!(probe.log(1), vec![]);

        probe.release(1);
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![Op::Position(7, Origin::new(10, 0)), Op::Finish]
        );
    }

    /// Each frame of a motion reaches the app as a batch of its own. Some
    /// apps take longer to finish a batch than a frame lasts (Chromium
    /// rebuilds its accessibility tree when `AXEnhancedUserInterface` comes
    /// back on), so the app finishes once after the motion, not between
    /// frames, and a subsequent flush with no writes does not finish it again.
    #[test]
    fn an_app_finishes_once_after_the_frames_of_one_motion() {
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        for x in [10, 20, 30] {
            writers.push(1, key(7), moved(7, x));
            assert!(writers.wait_landed(1, key(7), SECOND));
        }
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(7, Origin::new(10, 0)),
                Op::Position(7, Origin::new(20, 0)),
                Op::Position(7, Origin::new(30, 0)),
            ]
        );
        assert!(writers.flush(SECOND));
        let expected = vec![
            Op::Position(7, Origin::new(10, 0)),
            Op::Position(7, Origin::new(20, 0)),
            Op::Position(7, Origin::new(30, 0)),
            Op::Finish,
        ];
        assert_eq!(probe.log(1), expected);
        assert!(writers.flush(SECOND));
        assert_eq!(probe.log(1), expected);
    }

    /// The writer finishes its app once writes stop for the settle time,
    /// without leaving, and finishes it again after the next write.
    #[test]
    fn an_app_finishes_once_writes_stop_for_the_settle_time() {
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, SECOND, Duration::from_millis(50));
        writers.push(1, key(7), moved(7, 10));
        let deadline = Instant::now() + SECOND;
        while probe.log(1).last() != Some(&Op::Finish) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(writers.writers(), 1);

        writers.push(1, key(7), moved(7, 20));
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(7, Origin::new(10, 0)),
                Op::Finish,
                Op::Position(7, Origin::new(20, 0)),
                Op::Finish,
            ]
        );
    }

    /// The engine exits once a flush returns, so a flush finishes every app
    /// at once, also one whose write it caught before the writer took it.
    #[test]
    fn a_flush_does_not_wait_out_the_settle_time() {
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        for x in 0..50 {
            writers.push(1, key(7), moved(7, x));
            assert!(writers.flush(SECOND), "flush {x} timed out");
        }
        assert_eq!(probe.log(1).last(), Some(&Op::Finish));
    }

    /// One app's windows in a row move one at a time. The window at the back
    /// of the motion goes first, so a window that has moved overlaps the one
    /// ahead of it until that one moves, instead of leaving the desktop
    /// showing between them.
    #[test]
    fn an_apps_windows_move_from_the_back_of_the_motion() {
        for dx in [-300, 300] {
            let (probe, entered) = Probe::new();
            let writers = writers(&probe, SECOND, SETTLE);
            probe.hold(1);
            writers.push(1, key(99), moved(99, 0));
            assert_eq!(entered.recv_timeout(SECOND), Ok(1));
            for window in 0..6_u32 {
                let x = window.cast_signed() * 400;
                writers.push(1, key(window), slid(window, x, x + dx));
            }
            probe.release(1);
            assert!(writers.flush(SECOND));

            let order = probe
                .log(1)
                .into_iter()
                .filter_map(|op| match op {
                    Op::Position(window, _) if window != 99 => Some(window),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let mut back_first = (0..6).collect::<Vec<_>>();
            if dx < 0 {
                back_first.reverse();
            }
            assert_eq!(order, back_first, "moving by {dx}");
        }
    }

    /// Frames asked for while an earlier write is in flight replace each
    /// other, so the app gets only the newest once it answers. A position
    /// and a later size merge into one write of both.
    #[test]
    fn requests_queued_behind_a_hung_write_collapse_to_the_newest() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(7), moved(7, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));

        writers.push(1, key(7), moved(7, 20));
        writers.push(1, key(7), moved(7, 30));
        writers.push(1, key(7), moved(7, 40));
        writers.push(1, key(7), resized(7, IRect::new(40, 0, 240, 100)));
        probe.release(1);

        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(7, Origin::new(10, 0)),
                Op::Size(7, Size::new(200, 100)),
                Op::Position(7, Origin::new(40, 0)),
                Op::Finish,
            ]
        );
    }

    #[test]
    fn flush_waits_for_the_write_in_flight() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(7), moved(7, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));

        assert!(!writers.flush(Duration::from_millis(30)));

        let releaser = {
            let probe = probe.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                probe.release(1);
            })
        };
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![Op::Position(7, Origin::new(10, 0)), Op::Finish]
        );
        releaser.join().unwrap();
    }

    #[test]
    fn an_idle_writer_exits_and_comes_back_on_demand() {
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, Duration::from_millis(20), SETTLE);
        writers.push(1, key(7), moved(7, 10));
        assert!(writers.flush(SECOND));
        assert_eq!(writers.writers(), 1);

        let deadline = Instant::now() + SECOND;
        while writers.writers() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(writers.writers(), 0);

        writers.push(1, key(7), moved(7, 20));
        assert!(writers.flush(SECOND));
        assert_eq!(probe.opened.load(Ordering::SeqCst), 2);
        assert_eq!(
            probe.log(1),
            vec![
                Op::Position(7, Origin::new(10, 0)),
                Op::Finish,
                Op::Position(7, Origin::new(20, 0)),
                Op::Finish,
            ]
        );
    }

    /// A writer that never waits gives up after every batch, so these pushes
    /// keep landing right as their writer is leaving, and the pauses let it
    /// actually leave. A push that lost the race against the exit would be
    /// missing from the log.
    #[test]
    fn a_push_racing_an_idle_exit_is_never_lost() {
        const PUSHES: u32 = 20_000;
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, Duration::ZERO, Duration::ZERO);
        let keys: Vec<_> = (0..PUSHES).map(|_| WriteKey::next()).collect();
        for (window, key) in (0..PUSHES).zip(&keys) {
            writers.push(1, *key, moved(window, window.cast_signed()));
            if window % 1000 == 999 {
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert!(writers.flush(Duration::from_secs(5)));

        let mut landed = probe
            .log(1)
            .into_iter()
            .filter_map(|op| match op {
                Op::Position(window, origin) => Some((window, origin.x)),
                _ => None,
            })
            .collect::<Vec<_>>();
        landed.sort_unstable();
        assert_eq!(
            landed,
            (0..PUSHES)
                .map(|window| (window, window.cast_signed()))
                .collect::<Vec<_>>()
        );
        assert!(probe.opened.load(Ordering::SeqCst) > 1);
    }

    #[test]
    fn staged_resize_places_window_unless_settled_already_at_origin() {
        struct StageSink {
            reads: Vec<Option<IRect>>,
            positions: Vec<Origin>,
        }

        impl WriteSink for StageSink {
            type Window = ();

            fn set_position(&mut self, (): &(), origin: Origin) {
                self.positions.push(origin);
            }

            fn set_size(&mut self, (): &(), _size: Size) {}

            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                self.reads.remove(0)
            }

            fn raise(&mut self, (): &()) {}

            fn take_unanswered(&mut self) -> bool {
                false
            }

            fn finish(&mut self) {}
        }

        let from = IRect::new(0, 0, 100, 100);
        let size = Size::new(500, 100);
        let origin = Origin::new(300, 0);
        let partial = IRect::new(0, 0, 200, 100);
        let staged_full = IRect::new(-300, 0, 200, 100);

        // Settled frame still sits at staging origin -> moves to target origin.
        let mut moved = StageSink {
            reads: vec![Some(partial), Some(staged_full), Some(staged_full)],
            positions: Vec::new(),
        };
        let res = resize(&mut moved, &(), from, size, origin);
        assert!(res.placed);
        assert_eq!(moved.positions, vec![Origin::new(-300, 0), origin]);

        // Unreadable settled frame -> conservatively moves to target origin.
        let mut unreadable = StageSink {
            reads: vec![Some(partial), Some(staged_full), None],
            positions: Vec::new(),
        };
        let res = resize(&mut unreadable, &(), from, size, origin);
        assert!(res.placed);
        assert_eq!(unreadable.positions, vec![Origin::new(-300, 0), origin]);

        // Settled frame already sits at target origin -> skips redundant move.
        let at_origin = IRect::new(300, 0, 800, 100);
        let mut already = StageSink {
            reads: vec![Some(partial), Some(staged_full), Some(at_origin)],
            positions: Vec::new(),
        };
        let res = resize(&mut already, &(), from, size, origin);
        assert!(res.placed);
        assert_eq!(already.positions, vec![Origin::new(-300, 0)]);
    }

    /// Waits up to a second for `answer`, then takes it.
    fn answered<T>(answer: &Answer<T>) -> Option<T> {
        answer.wait(SECOND);
        answer.take()
    }

    /// Polls `writes` until its read is ready, for up to a second.
    fn read_ready(
        writes: &mut FrameWrites<FakeApp>,
        read: impl Fn() -> Result<IRect> + Clone + Send + 'static,
    ) -> Result<IRect> {
        let deadline = Instant::now() + SECOND;
        loop {
            if let Poll::Ready(frame) = writes.poll_frame(Some(1), false, read.clone()) {
                return frame;
            }
            assert!(Instant::now() < deadline, "the read was never answered");
            thread::sleep(Duration::from_millis(2));
        }
    }

    const READ_A: IRect = IRect {
        min: bevy::math::IVec2::new(10, 0),
        max: bevy::math::IVec2::new(110, 100),
    };
    const READ_B: IRect = IRect {
        min: bevy::math::IVec2::new(20, 0),
        max: bevy::math::IVec2::new(120, 100),
    };

    /// A question goes to the app after the writes queued before it, so its
    /// answer sees them.
    #[test]
    fn a_question_is_asked_after_the_writes_queued_before_it() {
        let (probe, _entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        writers.push(1, key(7), moved(7, 10));
        let seen = probe.clone();
        let answer = writers.ask(1, move || seen.log(1));
        assert_eq!(
            answered(&answer),
            Some(vec![Op::Position(7, Origin::new(10, 0))])
        );
    }

    /// Asking a hung app does not wait for it. Waiting briefly gives up, and
    /// the next brief wait on that app returns at once, so a frame that asks
    /// about each of a busy app's windows waits for it only once.
    #[test]
    fn a_question_does_not_wait_for_a_hung_app() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(7), moved(7, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));

        let started = Instant::now();
        let answer = writers.ask(1, || 5);
        let gave_up = !writers.wait_briefly(1, &answer);
        let first_wait = started.elapsed();
        let again = Instant::now();
        let second = writers.ask(1, || 6);
        let gave_up_again = !writers.wait_briefly(1, &second);
        let second_wait = again.elapsed();
        probe.release(1);

        assert!(gave_up && gave_up_again, "the hung app answered");
        assert!(
            first_wait < Duration::from_millis(100),
            "the first wait took {first_wait:?}"
        );
        assert!(
            second_wait < ANSWER_WAIT,
            "the second wait took {second_wait:?}"
        );
        assert_eq!(answered(&answer), Some(5));
        assert_eq!(answered(&second), Some(6));
    }

    /// An app that left a write unanswered gets it again only after the
    /// batch's other windows, which no longer wait behind the retry.
    #[test]
    fn a_retry_waits_for_the_other_windows_of_its_batch() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        // A held raise keeps both writes queued for one batch.
        probe.hold(1);
        writers.raise(1, 9);
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        writers.push(1, key(7), moved(7, 10));
        writers.push(1, key(8), moved(8, 20));
        probe.unanswered.store(1, Ordering::SeqCst);
        probe.release(1);
        assert!(writers.flush(SECOND));
        assert_eq!(
            probe.log(1),
            vec![
                Op::Raise(9),
                Op::Position(8, Origin::new(20, 0)),
                Op::Position(7, Origin::new(10, 0)),
                Op::Finish,
            ]
        );
    }

    /// An app that answers at once has its frame read in the same call, and
    /// a question alone never calls `finish`.
    #[test]
    fn a_frame_read_of_an_app_that_answers_at_once_is_ready_at_once() {
        let (probe, _entered) = Probe::new();
        let pool = Arc::new(writers(&probe, SECOND, SETTLE));
        let mut writes = FrameWrites::new(pool.clone());
        assert!(matches!(
            writes.poll_frame(Some(1), false, || Ok(READ_A)),
            Poll::Ready(Ok(READ_A))
        ));
        assert_eq!(writes.frame(), READ_A);
        assert!(pool.flush(SECOND));
        assert_eq!(probe.log(1), vec![]);
    }

    /// A hung app holds up no read of its window's frame. The read is
    /// ready once the app answers.
    #[test]
    fn a_frame_read_does_not_wait_for_a_hung_app() {
        let (probe, entered) = Probe::new();
        let mut writes = FrameWrites::new(Arc::new(writers(&probe, SECOND, SETTLE)));
        probe.hold(1);
        writes.reposition(Some(1), || 7, Origin::new(10, 0));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));

        let started = Instant::now();
        let first = writes.poll_frame(Some(1), false, || Ok(READ_A));
        let second = writes.poll_frame(Some(1), false, || Ok(READ_B));
        let took = started.elapsed();
        probe.release(1);

        assert!(first.is_pending() && second.is_pending());
        assert!(took < Duration::from_millis(100), "the reads took {took:?}");
        assert_eq!(read_ready(&mut writes, || Ok(READ_B)).ok(), Some(READ_A));
    }

    /// A move the app reports after a read was asked may come after the
    /// app answered it, so the read is asked again.
    #[test]
    fn a_fresh_notification_asks_for_the_frame_again() {
        let (probe, entered) = Probe::new();
        let mut writes = FrameWrites::new(Arc::new(writers(&probe, SECOND, SETTLE)));
        probe.hold(1);
        writes.reposition(Some(1), || 7, Origin::new(10, 0));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));

        assert!(
            writes
                .poll_frame(Some(1), false, || Ok(READ_A))
                .is_pending()
        );
        assert!(writes.poll_frame(Some(1), true, || Ok(READ_B)).is_pending());
        probe.release(1);

        assert_eq!(read_ready(&mut writes, || Ok(READ_A)).ok(), Some(READ_B));
    }

    /// A read overtaken by a newer write is dropped immediately so the writer
    /// skips the stale read and runs only the read asked after the write.
    #[test]
    fn a_frame_read_a_newer_write_overtook_is_asked_again() {
        let (probe, entered) = Probe::new();
        let mut writes = FrameWrites::new(Arc::new(writers(&probe, SECOND, SETTLE)));
        probe.hold(1);
        writes.reposition(Some(1), || 7, Origin::new(10, 0));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));
        let overtaken_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = overtaken_calls.clone();
        assert!(
            writes
                .poll_frame(Some(1), false, move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(READ_A)
                })
                .is_pending()
        );
        writes.reposition(Some(1), || 7, Origin::new(20, 0));
        probe.release(1);

        assert_eq!(read_ready(&mut writes, || Ok(READ_B)).ok(), Some(READ_B));
        assert_eq!(
            overtaken_calls.load(Ordering::SeqCst),
            0,
            "the overtaken read must be skipped once the newer write drops it"
        );
    }

    /// A queued question whose caller already dropped its `Answer` is skipped
    /// by the writer without calling the app, so abandoned reads never pile
    /// up behind a busy app.
    #[test]
    fn an_abandoned_question_is_skipped_by_the_writer() {
        let (probe, entered) = Probe::new();
        let writers = writers(&probe, SECOND, SETTLE);
        probe.hold(1);
        writers.push(1, key(7), moved(7, 10));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));

        let abandoned_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = abandoned_calls.clone();
        let dropped = writers.ask(1, move || {
            calls.fetch_add(1, Ordering::SeqCst);
            1
        });
        let kept = writers.ask(1, || 2);
        drop(dropped);
        probe.release(1);

        assert_eq!(answered(&kept), Some(2));
        assert_eq!(
            abandoned_calls.load(Ordering::SeqCst),
            0,
            "the dropped question must not run on the writer"
        );
    }

    /// Replacing a pending frame read with a fresh one drops the old `Answer`,
    /// so the writer skips the superseded read instead of running both.
    #[test]
    fn a_fresh_frame_read_skips_the_superseded_read() {
        let (probe, entered) = Probe::new();
        let mut writes = FrameWrites::new(Arc::new(writers(&probe, SECOND, SETTLE)));
        probe.hold(1);
        writes.reposition(Some(1), || 7, Origin::new(10, 0));
        assert_eq!(entered.recv_timeout(SECOND), Ok(1));

        let stale_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = stale_calls.clone();
        assert!(
            writes
                .poll_frame(Some(1), false, move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(READ_A)
                })
                .is_pending()
        );
        assert!(writes.poll_frame(Some(1), true, || Ok(READ_B)).is_pending());
        probe.release(1);

        assert_eq!(read_ready(&mut writes, || Ok(READ_A)).ok(), Some(READ_B));
        assert_eq!(
            stale_calls.load(Ordering::SeqCst),
            0,
            "the superseded frame read must not run on the writer"
        );
    }

    /// Changing window padding keeps the logical slot identical while changing
    /// the native inset. Rebasing the tracked frame through old->new margins
    /// makes `FrameWrites::place` write the new native frame.
    #[test]
    fn rebasing_tracked_frame_for_padding_change_writes_new_inset_frame() {
        use crate::manager::Margins;
        use bevy::math::IVec2;

        let (probe, _entered) = Probe::new();
        let pool = Arc::new(writers(&probe, SECOND, SETTLE));
        let mut writes = FrameWrites::new(pool.clone());
        let slot = IRect::new(0, 20, 800, 620);
        let old_margins = Margins::padding(IVec2::ZERO);
        let new_margins = Margins::padding(IVec2::new(20, 10));

        writes.track(slot);
        let shown = old_margins.shown(writes.frame());
        writes.track(new_margins.tracked(shown));

        writes.place(Some(1), || 7, slot);
        assert!(pool.flush(SECOND));
        assert_eq!(writes.frame(), slot);
        let applied: Vec<_> = probe
            .log(1)
            .into_iter()
            .filter(|op| matches!(op, Op::Position(..) | Op::Size(..)))
            .collect();
        assert_eq!(
            applied,
            vec![Op::Size(7, slot.size()), Op::Position(7, slot.min)],
            "writer must emit both resize and move for the new padded inset"
        );
    }

    /// An app that applies AX writes asynchronously can still report its
    /// pre-write frame when `update_frame` reads it. Reverting back to that
    /// earlier frame before the delayed write lands must still send both
    /// position and size so the revert lands after the delayed write.
    #[test]
    fn reverted_write_after_stale_read_supersedes_delayed_write() {
        let (probe, _entered) = Probe::new();
        let pool = Arc::new(writers(&probe, SECOND, SETTLE));
        let start = IRect::new(-342, 20, 58, 768);
        let moved = IRect::new(0, 20, 400, 394);
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        writes.place(Some(1), || 7, moved);
        assert!(pool.flush(SECOND));
        // App has not applied `moved` yet, so readback returns `start`.
        assert_eq!(writes.update_frame(Some(1), || Ok(start)).ok(), Some(start));
        // A size-only write (such as EDGE_RELEASE) must not clear the unseen origin.
        let release_size = Size::new(400, 274);
        writes.resize(Some(1), || 7, release_size);
        assert!(pool.flush(SECOND));
        assert_eq!(writes.update_frame(Some(1), || Ok(start)).ok(), Some(start));

        let before_revert = probe.log(1).len();
        writes.place(Some(1), || 7, start);
        assert!(pool.flush(SECOND));
        let revert_ops: Vec<_> = probe.log(1)[before_revert..]
            .iter()
            .copied()
            .filter(|op| matches!(op, Op::Position(..) | Op::Size(..)))
            .collect();
        assert_eq!(
            revert_ops,
            vec![Op::Size(7, start.size()), Op::Position(7, start.min)],
            "revert back to the pre-write frame must emit both size and position"
        );
    }

    /// Adopting an external OS-reported origin or size clears the matching
    /// unseen write so `commit_window_frame` does not echo AX writes back on
    /// every drag or edge-resize frame.
    #[test]
    fn adopted_external_frame_emits_no_echo_write() {
        let (probe, _entered) = Probe::new();
        let pool = Arc::new(writers(&probe, SECOND, SETTLE));
        let start = IRect::new(0, 20, 400, 768);
        let placed = IRect::new(100, 20, 500, 768);
        let dragged = IRect::new(160, 20, 620, 700);
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        writes.place(Some(1), || 7, placed);
        assert!(pool.flush(SECOND));
        assert_eq!(
            writes.update_frame(Some(1), || Ok(dragged)).ok(),
            Some(dragged)
        );
        writes.adopt_origin();
        writes.adopt_size();

        let before = probe.log(1).len();
        writes.reposition(Some(1), || 7, dragged.min);
        writes.resize(Some(1), || 7, dragged.size());
        assert!(pool.flush(SECOND));
        assert_eq!(
            probe.log(1).len(),
            before,
            "adopted external origin/size must not echo writes back to the app"
        );
    }

    /// Rebasing margins shifts any unseen write into the new tracked space so
    /// a later write to the same shown rect is recognized as already in place
    /// while a revert to a different shown rect still writes.
    #[test]
    fn rebase_shifts_unseen_write_into_new_margin_coordinates() {
        use crate::manager::Margins;
        use bevy::math::IVec2;

        let (probe, _entered) = Probe::new();
        let pool = Arc::new(writers(&probe, SECOND, SETTLE));
        let old = Margins::padding(IVec2::new(10, 10));
        let new = Margins::padding(IVec2::ZERO);
        let start = IRect::new(0, 20, 400, 768);
        let moved = IRect::new(100, 20, 500, 768);
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        writes.place(Some(1), || 7, moved);
        assert!(pool.flush(SECOND));
        assert_eq!(writes.update_frame(Some(1), || Ok(start)).ok(), Some(start));

        let shown = old.shown(writes.frame());
        let rebased_start = new.tracked(shown);
        writes.rebase(old.min - new.min, (new.min + new.max) - (old.min + old.max));

        let before = probe.log(1).len();
        writes.place(Some(1), || 7, rebased_start);
        assert!(pool.flush(SECOND));
        let ops: Vec<_> = probe.log(1)[before..]
            .iter()
            .copied()
            .filter(|op| matches!(op, Op::Position(..) | Op::Size(..)))
            .collect();
        assert_eq!(
            ops,
            vec![Op::Position(7, rebased_start.min)],
            "rebased unseen origin must still force a position write on revert"
        );
    }

    /// If a delayed write (`start -> moved`) is followed by an unanswered
    /// revert (`moved -> start`), a stale readback of `start` clears the
    /// unanswered fallback and must still preserve `moved` as unseen so a
    /// subsequent `place(start)` re-sends `start` to supersede `moved`.
    #[test]
    fn stale_read_after_unanswered_revert_preserves_unseen_previous_write() {
        let start = IRect::new(0, 40, 400, 640);
        let moved = IRect::new(500, 40, 900, 640);
        let state = Arc::new(Mutex::new(FlakySinkState {
            os_frame: start,
            max_width: None,
            unanswered_remaining: 0,
            unanswered_sizes: 0,
            wrote_since_finish: false,
            finish_without_write: false,
        }));
        let shared_state = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| FlakySink {
            state: shared_state.clone(),
            saw_unanswered: false,
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        // Write `moved` succeeds on the wire; app has not applied it yet.
        writes.place(Some(1), || (), moved);
        assert!(pool.flush(SECOND));
        lock(&state).os_frame = start;

        // Revert back to `start` goes unanswered on both attempts.
        lock(&state).unanswered_remaining = 4;
        writes.place(Some(1), || (), start);
        assert!(pool.flush(SECOND));
        assert_eq!(writes.frame(), moved);

        // Stale readback observes pre-write `start`, clearing `unanswered`.
        assert_eq!(writes.update_frame(Some(1), || Ok(start)).ok(), Some(start));

        // App recovers and applies the earlier delayed write `moved`.
        {
            let mut s = lock(&state);
            s.unanswered_remaining = 0;
            s.os_frame = moved;
        }
        // Re-issuing `place(start)` must NOT skip as already in place.
        writes.place(Some(1), || (), start);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).os_frame,
            start,
            "place(start) after stale read of unanswered revert must supersede delayed moved write"
        );
    }

    /// Delayed shrink (`400 -> 300`), stale read (`400`), then grow (`600`)
    /// must compare resize staging against the observed width (`400`), not the
    /// unseen width (`300`), so the writer does not falsely stage offscreen and
    /// leave the window stranded at the staging origin when delayed writes land.
    #[test]
    fn delayed_shrink_then_grow_does_not_strand_at_staging_origin() {
        #[derive(Default)]
        struct DelayedState {
            os_frame: IRect,
            queued: Vec<Op>,
        }
        struct DelayedSink(Arc<Mutex<DelayedState>>);
        impl WriteSink for DelayedSink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.0).queued.push(Op::Position(0, origin));
            }
            fn set_size(&mut self, (): &(), size: Size) {
                lock(&self.0).queued.push(Op::Size(0, size));
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.0).os_frame)
            }
            fn raise(&mut self, (): &()) {}
            fn finish(&mut self) {}
        }

        let start = IRect::new(400, 40, 800, 640);
        let state = Arc::new(Mutex::new(DelayedState {
            os_frame: start,
            queued: Vec::new(),
        }));
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| {
            DelayedSink(shared.clone())
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        writes.resize(Some(1), || (), Size::new(300, 600));
        assert!(pool.flush(SECOND));
        assert_eq!(writes.update_frame(Some(1), || Ok(start)).ok(), Some(start));

        writes.resize(Some(1), || (), Size::new(600, 600));
        assert!(pool.flush(SECOND));

        // Apply all delayed writes in FIFO order.
        let mut frame = start;
        for op in lock(&state).queued.drain(..) {
            match op {
                Op::Position(_, origin) => {
                    frame = IRect::from_corners(origin, origin + frame.size());
                }
                Op::Size(_, size) => {
                    frame = IRect::from_corners(frame.min, frame.min + size);
                }
                _ => {}
            }
        }
        assert_eq!(
            frame,
            IRect::new(400, 40, 1000, 640),
            "delayed shrink-then-grow must not strand the window at a staging origin"
        );
    }

    /// When a combined write's move is accepted asynchronously while its size
    /// goes unanswered, an intervening stale read of the pre-write frame must
    /// keep the unseen origin so a subsequent revert back to the pre-write
    /// frame still writes position and supersedes the delayed move.
    #[test]
    fn partially_unanswered_write_with_delayed_move_and_stale_read_is_not_skipped() {
        struct DelayedMoveUnansweredSizeState {
            os_frame: IRect,
            queued_origins: Vec<Origin>,
            unanswered_sizes: usize,
        }
        struct DelayedMoveUnansweredSizeSink {
            state: Arc<Mutex<DelayedMoveUnansweredSizeState>>,
            saw_unanswered: bool,
        }
        impl WriteSink for DelayedMoveUnansweredSizeSink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.state).queued_origins.push(origin);
            }
            fn set_size(&mut self, (): &(), size: Size) {
                let mut s = lock(&self.state);
                if s.unanswered_sizes > 0 {
                    s.unanswered_sizes -= 1;
                    self.saw_unanswered = true;
                    return;
                }
                s.os_frame.max = s.os_frame.min + size;
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.state).os_frame)
            }
            fn raise(&mut self, (): &()) {}
            fn take_unanswered(&mut self) -> bool {
                std::mem::take(&mut self.saw_unanswered)
            }
            fn finish(&mut self) {}
        }

        let start = IRect::new(0, 40, 400, 640);
        // Narrower than `start`, so `apply` moves first, then tries to resize.
        let target = IRect::new(500, 40, 800, 640);
        let state = Arc::new(Mutex::new(DelayedMoveUnansweredSizeState {
            os_frame: start,
            queued_origins: Vec::new(),
            unanswered_sizes: 2,
        }));
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| {
            DelayedMoveUnansweredSizeSink {
                state: shared.clone(),
                saw_unanswered: false,
            }
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        writes.place(Some(1), || (), target);
        assert!(pool.flush(SECOND));
        // Stale read observes `start` before the async move to `target.min` lands.
        assert_eq!(writes.update_frame(Some(1), || Ok(start)).ok(), Some(start));

        // Revert to `start` must not skip position, so `start.min` queues after `target.min`.
        writes.place(Some(1), || (), start);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).queued_origins.last().copied(),
            Some(start.min),
            "revert after partially unanswered delayed move must still write origin"
        );
    }

    /// Start at A, queue delayed move B, then queue move C with an unanswered
    /// resize. Reading stale A marks origin uncertain (`Unknown`); when B
    /// lands and is read back, uncertainty must remain so `reposition(B)`
    /// still writes B and supersedes delayed C.
    #[test]
    fn second_stale_read_after_partially_unanswered_move_is_not_skipped() {
        struct TwoReadState {
            os_frame: IRect,
            queued_origins: Vec<Origin>,
            unanswered_sizes: usize,
        }
        struct TwoReadSink {
            state: Arc<Mutex<TwoReadState>>,
            saw_unanswered: bool,
        }
        impl WriteSink for TwoReadSink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.state).queued_origins.push(origin);
            }
            fn set_size(&mut self, (): &(), size: Size) {
                let mut s = lock(&self.state);
                if s.unanswered_sizes > 0 {
                    s.unanswered_sizes -= 1;
                    self.saw_unanswered = true;
                    return;
                }
                s.os_frame.max = s.os_frame.min + size;
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.state).os_frame)
            }
            fn raise(&mut self, (): &()) {}
            fn take_unanswered(&mut self) -> bool {
                std::mem::take(&mut self.saw_unanswered)
            }
            fn finish(&mut self) {}
        }

        let frame_a = IRect::new(0, 40, 400, 640);
        let frame_b = IRect::new(200, 40, 600, 640);
        // Narrower than B, so `apply` moves to C first and then leaves size unanswered.
        let frame_c = IRect::new(500, 40, 800, 640);
        let state = Arc::new(Mutex::new(TwoReadState {
            os_frame: frame_a,
            queued_origins: Vec::new(),
            unanswered_sizes: 0,
        }));
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| TwoReadSink {
            state: shared.clone(),
            saw_unanswered: false,
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(frame_a);

        // Delayed move B succeeds on the wire; OS still shows A.
        writes.reposition(Some(1), || (), frame_b.min);
        assert!(pool.flush(SECOND));

        // Combined move C + resize leaves resize unanswered while C's move is queued.
        lock(&state).unanswered_sizes = 2;
        writes.place(Some(1), || (), frame_c);
        assert!(pool.flush(SECOND));

        // First stale read sees A; second read sees B after B lands (before C lands).
        assert_eq!(
            writes.update_frame(Some(1), || Ok(frame_a)).ok(),
            Some(frame_a)
        );
        lock(&state).os_frame = frame_b;
        assert_eq!(
            writes.update_frame(Some(1), || Ok(frame_b)).ok(),
            Some(frame_b)
        );

        // `reposition(B)` must NOT skip, so B queues after delayed C.
        writes.reposition(Some(1), || (), frame_b.min);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).queued_origins.last().copied(),
            Some(frame_b.min),
            "reposition(B) after A-then-B reads must still write B to supersede delayed C"
        );
    }

    /// Start at A. A combined write queues move B asynchronously while its
    /// resize goes unanswered. With no intervening read, a revert to A also
    /// goes unanswered without applying. A subsequent stale read of A must
    /// still mark origin ambiguous so `reposition(A)` writes A after delayed B.
    #[test]
    fn chained_unanswered_revert_without_intervening_read_preserves_ambiguity() {
        struct ChainedState {
            os_frame: IRect,
            queued_origins: Vec<Origin>,
            unanswered_positions: usize,
            unanswered_sizes: usize,
        }
        struct ChainedSink {
            state: Arc<Mutex<ChainedState>>,
            saw_unanswered: bool,
        }
        impl WriteSink for ChainedSink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                let mut s = lock(&self.state);
                if s.unanswered_positions > 0 {
                    s.unanswered_positions -= 1;
                    self.saw_unanswered = true;
                    return;
                }
                s.queued_origins.push(origin);
            }
            fn set_size(&mut self, (): &(), size: Size) {
                let mut s = lock(&self.state);
                if s.unanswered_sizes > 0 {
                    s.unanswered_sizes -= 1;
                    self.saw_unanswered = true;
                    return;
                }
                s.os_frame.max = s.os_frame.min + size;
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.state).os_frame)
            }
            fn raise(&mut self, (): &()) {}
            fn take_unanswered(&mut self) -> bool {
                std::mem::take(&mut self.saw_unanswered)
            }
            fn finish(&mut self) {}
        }

        let frame_a = IRect::new(0, 40, 400, 640);
        // Narrower than A, so `apply` moves to B first and then fails resize.
        let frame_b = IRect::new(500, 40, 800, 640);
        let state = Arc::new(Mutex::new(ChainedState {
            os_frame: frame_a,
            queued_origins: Vec::new(),
            unanswered_positions: 0,
            unanswered_sizes: 2,
        }));
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| ChainedSink {
            state: shared.clone(),
            saw_unanswered: false,
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(frame_a);

        // Move B queues asynchronously; resize goes unanswered on both attempts.
        writes.place(Some(1), || (), frame_b);
        assert!(pool.flush(SECOND));

        // Without any read, revert to A and drop both attempts completely.
        {
            let mut s = lock(&state);
            s.unanswered_positions = 4;
            s.unanswered_sizes = 4;
        }
        writes.place(Some(1), || (), frame_a);
        assert!(pool.flush(SECOND));

        // Now app recovers and a stale read sees A before delayed B lands.
        {
            let mut s = lock(&state);
            s.unanswered_positions = 0;
            s.unanswered_sizes = 0;
        }
        assert_eq!(
            writes.update_frame(Some(1), || Ok(frame_a)).ok(),
            Some(frame_a)
        );

        // `reposition(A)` must still write A so it lands after delayed B.
        writes.reposition(Some(1), || (), frame_a.min);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).queued_origins.last().copied(),
            Some(frame_a.min),
            "reposition(A) after chained unanswered revert must still supersede delayed B"
        );
    }

    /// TLC counterexample regression: start at A, queue delayed move B, read
    /// stale A, then issue a combined write targeting B's origin whose resize
    /// goes unanswered after queuing a partial move. When B lands and is read
    /// back, both `rollback_from.min` and `unseen_origin` equal B.min, yet
    /// `track(B)` must keep origin ambiguous so `reposition(B)` still writes B
    /// to supersede any partial/staging move queued by the unanswered write.
    #[test]
    fn unanswered_write_with_matching_rollback_and_readback_stays_ambiguous() {
        struct StagingPartialState {
            os_frame: IRect,
            queued_origins: Vec<Origin>,
            unanswered_sizes: usize,
        }
        struct StagingPartialSink {
            state: Arc<Mutex<StagingPartialState>>,
            saw_unanswered: bool,
        }
        impl WriteSink for StagingPartialSink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.state).queued_origins.push(origin);
            }
            fn set_size(&mut self, (): &(), size: Size) {
                let mut s = lock(&self.state);
                if s.unanswered_sizes > 0 {
                    s.unanswered_sizes -= 1;
                    self.saw_unanswered = true;
                    return;
                }
                s.os_frame.max = s.os_frame.min + size;
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.state).os_frame)
            }
            fn raise(&mut self, (): &()) {}
            fn take_unanswered(&mut self) -> bool {
                std::mem::take(&mut self.saw_unanswered)
            }
            fn finish(&mut self) {}
        }

        let frame_a = IRect::new(0, 40, 400, 640);
        let origin_b = Origin::new(200, 40);
        let frame_b = IRect::from_corners(origin_b, origin_b + frame_a.size());
        // Narrower at the same origin B, so `apply` moves to B first and then
        // fails resize.
        let frame_b_narrow = IRect::new(200, 40, 500, 640);
        let state = Arc::new(Mutex::new(StagingPartialState {
            os_frame: frame_a,
            queued_origins: Vec::new(),
            unanswered_sizes: 0,
        }));
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| {
            StagingPartialSink {
                state: shared.clone(),
                saw_unanswered: false,
            }
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(frame_a);

        // 1. Delayed move to B.
        writes.reposition(Some(1), || (), origin_b);
        assert!(pool.flush(SECOND));

        // 2. Stale read observes A while B is queued.
        assert_eq!(
            writes.update_frame(Some(1), || Ok(frame_a)).ok(),
            Some(frame_a)
        );

        // 3. Combined write targeting B's origin with an unanswered resize.
        lock(&state).unanswered_sizes = 2;
        writes.place(Some(1), || (), frame_b_narrow);
        assert!(pool.flush(SECOND));

        // 4. B lands and is read back (matching both rollback_from.min and unseen_origin).
        {
            let mut s = lock(&state);
            s.os_frame = frame_b;
            s.unanswered_sizes = 0;
            s.queued_origins.clear();
        }
        assert_eq!(
            writes.update_frame(Some(1), || Ok(frame_b)).ok(),
            Some(frame_b)
        );

        // 5. `reposition(B)` must NOT skip as already in place.
        writes.reposition(Some(1), || (), origin_b);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).queued_origins,
            vec![origin_b],
            "reposition(B) after unanswered write with matching rollback/readback must still write"
        );
    }

    /// Two successful async writes A -> B -> A can be read back while the OS
    /// is still at A before either lands. Reading A must not clear the pending
    /// FIFO writes; once B lands and is read back, `reposition(B)` must still
    /// write B so it lands after the queued A (S8).
    #[test]
    fn matching_stale_read_after_two_successful_fifo_writes_does_not_skip_revert() {
        struct FifoSink(Arc<Mutex<(IRect, Vec<Origin>)>>);
        impl WriteSink for FifoSink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.0).1.push(origin);
            }
            fn set_size(&mut self, (): &(), _: Size) {}
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.0).0)
            }
            fn raise(&mut self, (): &()) {}
            fn finish(&mut self) {}
        }

        let state = Arc::new(Mutex::new((
            IRect::new(0, 40, 400, 640),
            Vec::<Origin>::new(),
        )));

        let frame_a = IRect::new(0, 40, 400, 640);
        let frame_b = IRect::new(300, 40, 700, 640);
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| {
            FifoSink(shared.clone())
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(frame_a);

        // Queue B then A successfully without either landing yet.
        writes.reposition(Some(1), || (), frame_b.min);
        assert!(pool.flush(SECOND));
        writes.reposition(Some(1), || (), frame_a.min);
        assert!(pool.flush(SECOND));

        // Stale read observes A before [B, A] drain.
        assert_eq!(
            writes.update_frame(Some(1), || Ok(frame_a)).ok(),
            Some(frame_a)
        );

        // B lands first; read B while A is still queued.
        lock(&state).0 = frame_b;
        assert_eq!(
            writes.update_frame(Some(1), || Ok(frame_b)).ok(),
            Some(frame_b)
        );

        // `reposition(B)` must still write B so it lands after the queued A.
        writes.reposition(Some(1), || (), frame_b.min);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).1,
            vec![frame_b.min, frame_a.min, frame_b.min],
            "reposition(B) after A -> B -> A FIFO stale read must still supersede queued A"
        );
    }

    /// A size-only write that partially grows and stages a move offscreen
    /// before subsequent size attempts go unanswered must mark position as
    /// touched in unanswered tracking, so a stale read at the original origin
    /// keeps origin ambiguous and `reposition(origin)` supersedes the delayed
    /// staging move (S9).
    #[test]
    fn size_only_unanswered_write_that_staged_a_move_marks_origin_ambiguous() {
        struct StagingOnlyState {
            os_frame: IRect,
            queued_origins: Vec<Origin>,
            unanswered_sizes: usize,
            grew_partially: bool,
        }
        struct StagingOnlySink {
            state: Arc<Mutex<StagingOnlyState>>,
            saw_unanswered: bool,
        }
        impl WriteSink for StagingOnlySink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.state).queued_origins.push(origin);
            }
            fn set_size(&mut self, (): &(), size: Size) {
                let mut s = lock(&self.state);
                if !s.grew_partially {
                    // First set_size grows 400 -> 500 (partial growth), triggering
                    // offscreen staging to x = -100.
                    s.grew_partially = true;
                    s.os_frame.max.x = s.os_frame.min.x + 500;
                    return;
                }
                if s.unanswered_sizes > 0 {
                    s.unanswered_sizes -= 1;
                    self.saw_unanswered = true;
                    return;
                }
                s.os_frame.max = s.os_frame.min + size;
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.state).os_frame)
            }
            fn raise(&mut self, (): &()) {}
            fn take_unanswered(&mut self) -> bool {
                std::mem::take(&mut self.saw_unanswered)
            }
            fn finish(&mut self) {}
        }

        let start = IRect::new(0, 40, 400, 640);
        let partial = IRect::new(0, 40, 500, 640);
        let state = Arc::new(Mutex::new(StagingOnlyState {
            os_frame: start,
            queued_origins: Vec::new(),
            unanswered_sizes: 4,
            grew_partially: false,
        }));
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| {
            StagingOnlySink {
                state: shared.clone(),
                saw_unanswered: false,
            }
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        // Size-only grow 400 -> 600: partially reaches 500, queues staging move
        // to (-100, 40), and leaves subsequent size attempts unanswered.
        writes.resize(Some(1), || (), Size::new(600, 600));
        assert!(pool.flush(SECOND));
        assert!(
            lock(&state).queued_origins.contains(&Origin::new(-100, 40)),
            "expected offscreen staging move to be queued"
        );

        // App recovers; stale read observes original origin (0, 40) before the
        // delayed staging move lands.
        {
            let mut s = lock(&state);
            s.unanswered_sizes = 0;
            s.queued_origins.clear();
        }
        assert_eq!(
            writes.update_frame(Some(1), || Ok(partial)).ok(),
            Some(partial)
        );

        // `reposition((0, 40))` must NOT skip; it must supersede the delayed staging move.
        writes.reposition(Some(1), || (), start.min);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).queued_origins,
            vec![start.min],
            "reposition to original origin after size-only staged unanswered write must still write"
        );
    }

    /// Successful size-only staging must restore the original origin even when
    /// `read_frame` still reports the stale pre-staging origin, so the delayed
    /// staging move cannot land last (S10).
    #[test]
    fn successful_size_only_staging_restores_origin_despite_stale_read() {
        struct DelayedStageState {
            os_frame: IRect,
            queued_origins: Vec<Origin>,
            grew_partially: bool,
        }
        struct DelayedStageSink(Arc<Mutex<DelayedStageState>>);
        impl WriteSink for DelayedStageSink {
            type Window = ();
            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.0).queued_origins.push(origin);
            }
            fn set_size(&mut self, (): &(), size: Size) {
                let mut s = lock(&self.0);
                if s.grew_partially {
                    s.os_frame.max = s.os_frame.min + size;
                } else {
                    s.grew_partially = true;
                    s.os_frame.max.x = s.os_frame.min.x + 500;
                }
            }
            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(lock(&self.0).os_frame)
            }
            fn raise(&mut self, (): &()) {}
            fn finish(&mut self) {}
        }

        let start = IRect::new(0, 40, 400, 640);
        let state = Arc::new(Mutex::new(DelayedStageState {
            os_frame: start,
            queued_origins: Vec::new(),
            grew_partially: false,
        }));
        let shared = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| {
            DelayedStageSink(shared.clone())
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(start);

        writes.resize(Some(1), || (), Size::new(600, 600));
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).queued_origins,
            vec![Origin::new(-100, 40), start.min],
            "successful size-only staging must restore origin after staging even when settled read is stale"
        );
    }

    struct FlakySinkState {
        os_frame: IRect,
        max_width: Option<i32>,
        unanswered_remaining: usize,
        unanswered_sizes: usize,
        wrote_since_finish: bool,
        finish_without_write: bool,
    }

    struct FlakySink {
        state: Arc<Mutex<FlakySinkState>>,
        saw_unanswered: bool,
    }

    impl WriteSink for FlakySink {
        type Window = ();

        fn set_position(&mut self, (): &(), origin: Origin) {
            let mut s = lock(&self.state);
            s.wrote_since_finish = true;
            if s.unanswered_remaining > 0 {
                s.unanswered_remaining -= 1;
                self.saw_unanswered = true;
                return;
            }
            let size = s.os_frame.size();
            s.os_frame = IRect::from_corners(origin, origin + size);
        }

        fn set_size(&mut self, (): &(), size: Size) {
            let mut s = lock(&self.state);
            s.wrote_since_finish = true;
            if s.unanswered_remaining > 0 {
                s.unanswered_remaining -= 1;
                self.saw_unanswered = true;
                return;
            }
            if s.unanswered_sizes > 0 {
                s.unanswered_sizes -= 1;
                self.saw_unanswered = true;
                return;
            }
            let clamped = s
                .max_width
                .map_or(size, |cap| Size::new(size.x.min(cap), size.y));
            s.os_frame.max = s.os_frame.min + clamped;
        }

        fn read_frame(&mut self, (): &()) -> Option<IRect> {
            Some(lock(&self.state).os_frame)
        }

        fn raise(&mut self, (): &()) {}

        fn take_unanswered(&mut self) -> bool {
            std::mem::take(&mut self.saw_unanswered)
        }

        fn finish(&mut self) {
            let mut s = lock(&self.state);
            if !s.wrote_since_finish {
                s.finish_without_write = true;
            }
            s.wrote_since_finish = false;
        }
    }

    /// When both the initial write and its automatic retry go unanswered,
    /// `FrameWrites::frame()` must roll back to the last applied frame so a
    /// subsequent `place(same_target)` does not short-circuit as already in
    /// place, and any pre-write `size_limited` constraint is preserved.
    #[test]
    fn double_unanswered_write_rolls_back_frame_and_preserves_size_limited() {
        let initial = IRect::new(0, 40, 400, 640);
        let state = Arc::new(Mutex::new(FlakySinkState {
            os_frame: initial,
            max_width: None,
            // Each attempt moves, then asks again for the limited size.
            unanswered_remaining: 4,
            unanswered_sizes: 0,
            wrote_since_finish: false,
            finish_without_write: false,
        }));
        let shared_state = state.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| FlakySink {
            state: shared_state.clone(),
            saw_unanswered: false,
        }));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(initial);
        let limited = Some(Size::new(300, 600));
        *lock(&writes.size_limited) = limited;

        let target = IRect::new(500, 40, 900, 640);
        writes.place(Some(1), || (), target);
        assert!(pool.flush(SECOND));
        assert!(!lock(&state).wrote_since_finish);
        assert!(!lock(&state).finish_without_write);
        assert_eq!(*lock(&writes.size_limited), limited);
        assert_eq!(lock(&state).os_frame, initial, "both attempts were dropped");
        assert_eq!(
            writes.frame(),
            initial,
            "FrameWrites must roll back to last applied frame after double unanswered write"
        );

        // App recovers: re-issuing the identical `place(target)` must write it!
        writes.place(Some(1), || (), target);
        assert!(pool.flush(SECOND));
        assert_eq!(
            lock(&state).os_frame,
            target,
            "re-issuing the target frame after recovery must not short-circuit"
        );
        assert_eq!(writes.frame(), target);
        assert!(!lock(&state).wrote_since_finish);
        assert!(!lock(&state).finish_without_write);
    }

    /// An app can apply the move of a write and leave only its size
    /// unanswered. The window is then at neither the old nor the new frame,
    /// so a request for either one has to write both parts again.
    #[test]
    fn a_partly_applied_unanswered_write_is_written_again_in_full() {
        type Request = fn(&mut FrameWrites<FlakySink>, Option<Pid>);

        let initial = IRect::new(0, 40, 400, 640);
        // Narrower, so the write moves the window before it sizes it.
        let target = IRect::new(500, 40, 800, 640);
        let requests: [(&str, Request, IRect); 4] = [
            (
                "place the old frame",
                |writes, pid| writes.place(pid, || (), IRect::new(0, 40, 400, 640)),
                initial,
            ),
            (
                "place the new frame",
                |writes, pid| writes.place(pid, || (), IRect::new(500, 40, 800, 640)),
                target,
            ),
            (
                "move on from the new frame",
                |writes, pid| writes.reposition(pid, || (), Origin::new(0, 40)),
                IRect::new(0, 40, 300, 640),
            ),
            (
                "size the new frame again",
                |writes, pid| writes.resize(pid, || (), Size::new(400, 600)),
                IRect::new(500, 40, 900, 640),
            ),
        ];
        // With and without an app to queue behind.
        for pid in [Some(1), None] {
            for (name, request, expected) in requests {
                let state = Arc::new(Mutex::new(FlakySinkState {
                    os_frame: initial,
                    max_width: None,
                    unanswered_remaining: 0,
                    unanswered_sizes: if pid.is_some() { 2 } else { 1 },
                    wrote_since_finish: false,
                    finish_without_write: false,
                }));
                let shared_state = state.clone();
                let pool = Arc::new(WindowWriters::new(SECOND, SETTLE, move |_| FlakySink {
                    state: shared_state.clone(),
                    saw_unanswered: false,
                }));
                let mut writes = FrameWrites::new(pool.clone()).starting_at(initial);
                writes.place(pid, || (), target);
                assert!(pool.flush(SECOND));
                assert!(!lock(&state).wrote_since_finish, "{name}, {pid:?}");
                assert!(!lock(&state).finish_without_write, "{name}, {pid:?}");
                assert_eq!(
                    lock(&state).os_frame,
                    IRect::new(500, 40, 900, 640),
                    "{name}, {pid:?}: the app applied the move but not the size"
                );

                request(&mut writes, pid);
                assert!(pool.flush(SECOND));
                assert!(!lock(&state).wrote_since_finish, "{name}, {pid:?}");
                assert!(!lock(&state).finish_without_write, "{name}, {pid:?}");
                assert_eq!(lock(&state).os_frame, expected, "{name}, {pid:?}");
                assert_eq!(writes.frame(), expected, "{name}, {pid:?}");
            }
        }
    }

    #[test]
    fn prop_frame_writes_unanswered_retry_and_convergence() {
        let multiplier = prop_multiplier();
        let mut rng = crate::test_support::SplitMix64::new(0x5752_4954_E001 ^ prop_seed());
        let mut next_u64 = || rng.next_u64();

        for seed in 0..(20 * multiplier) {
            let initial = IRect::new(0, 40, 400, 640);
            let state = Arc::new(Mutex::new(FlakySinkState {
                os_frame: initial,
                max_width: None,
                unanswered_remaining: 0,
                unanswered_sizes: 0,
                wrote_since_finish: false,
                finish_without_write: false,
            }));
            let shared_state = state.clone();
            let pool = Arc::new(WindowWriters::new(
                Duration::from_millis(50),
                Duration::from_millis(5),
                move |_| FlakySink {
                    state: shared_state.clone(),
                    saw_unanswered: false,
                },
            ));
            let mut writes = FrameWrites::new(pool.clone()).starting_at(initial);

            for step in 0..15 {
                let x = i32::try_from((next_u64() % 5) * 150).unwrap();
                let w = i32::try_from(300 + (next_u64() % 4) * 100).unwrap();
                let next_frame = IRect::new(x, 40, x + w, 640);
                // Stochastically drop 0, 1, 2, or 4 writes (covering single retry
                // recovery and double unanswered rollback).
                let drops = match next_u64() % 4 {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    _ => 4,
                };
                lock(&state).unanswered_remaining = drops;

                let desired = match next_u64() % 4 {
                    0 => {
                        writes.place(Some(1), || (), next_frame);
                        next_frame
                    }
                    1 => {
                        let target = IRect::from_corners(
                            next_frame.min,
                            next_frame.min + writes.frame().size(),
                        );
                        writes.reposition(Some(1), || (), next_frame.min);
                        target
                    }
                    2 => {
                        let base = writes.frame().min;
                        let target = IRect::from_corners(base, base + next_frame.size());
                        writes.resize(Some(1), || (), next_frame.size());
                        target
                    }
                    _ => {
                        assert!(pool.flush(SECOND));
                        let observed = lock(&state).os_frame;
                        writes.track(observed);
                        observed
                    }
                };

                // Wait for the batch, clear flakiness, and re-assert `desired`:
                // OS frame must ALWAYS converge to `desired` without getting
                // stuck on an unapplied optimistic frame.
                assert!(
                    pool.flush(SECOND),
                    "seed={seed} step={step}: flush timed out"
                );
                assert!(
                    !lock(&state).wrote_since_finish,
                    "seed={seed} step={step}: flush returned with unfinished writes"
                );
                lock(&state).unanswered_remaining = 0;
                writes.place(Some(1), || (), desired);
                assert!(pool.flush(SECOND));
                assert_eq!(
                    lock(&state).os_frame,
                    desired,
                    "seed={seed} step={step}: OS frame failed to converge to {desired:?} after unanswered write(s)"
                );
                assert_eq!(writes.frame(), desired);
                assert!(
                    !lock(&state).wrote_since_finish,
                    "seed={seed} step={step}: flush returned with unfinished writes"
                );
                assert!(
                    !lock(&state).finish_without_write,
                    "seed={seed} step={step}: finish ran without a prior write"
                );
            }
        }
    }

    /// What waits at a cancel never reaches the app, whether the writer has taken
    /// it or not. What comes after it does.
    #[test]
    fn a_cancel_drops_what_waits_and_takes_new_writes() {
        struct HeldSink {
            started: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
            applied: Arc<Mutex<Vec<Origin>>>,
        }

        impl WriteSink for HeldSink {
            type Window = ();

            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.applied).push(origin);
            }

            fn set_size(&mut self, (): &(), _size: Size) {}

            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                None
            }

            fn raise(&mut self, (): &()) {
                self.started.wait();
                self.release.wait();
            }

            fn finish(&mut self) {}
        }

        let started = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let applied = Arc::new(Mutex::new(Vec::new()));
        let sink = (started.clone(), release.clone(), applied.clone());
        let pool = Arc::new(WindowWriters::new(SECOND, SECOND, move |_| HeldSink {
            started: sink.0.clone(),
            release: sink.1.clone(),
            applied: sink.2.clone(),
        }));
        let mut windows = [(); 3].map(|()| FrameWrites::new(pool.clone()));

        // The writer holds in the raise. Depending on when it woke, it has taken
        // the first write with it or not.
        pool.raise(1, ());
        windows[0].reposition(Some(1), || (), Origin::new(10, 0));
        started.wait();
        windows[1].reposition(Some(1), || (), Origin::new(20, 0));
        pool.cancel();
        windows[2].reposition(Some(1), || (), Origin::new(30, 0));
        release.wait();

        assert!(pool.wait_writes_landed(SECOND));
        assert_eq!(*lock(&applied), [Origin::new(30, 0)]);
    }

    #[test]
    fn abort_and_finish_discards_queued_writes_and_finishes_active_sink() {
        struct BlockingSink {
            started: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
            applied: Arc<Mutex<Vec<Origin>>>,
            resizes: Arc<AtomicUsize>,
            finishes: Arc<AtomicUsize>,
        }

        impl WriteSink for BlockingSink {
            type Window = ();

            fn set_position(&mut self, (): &(), origin: Origin) {
                let mut applied = lock(&self.applied);
                let first = applied.is_empty();
                applied.push(origin);
                drop(applied);
                if first {
                    self.started.wait();
                    self.release.wait();
                }
            }

            fn set_size(&mut self, (): &(), _size: Size) {
                self.resizes.fetch_add(1, Ordering::SeqCst);
            }

            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                Some(IRect::new(0, 0, 100, 100))
            }

            fn raise(&mut self, (): &()) {}

            fn finish(&mut self) {
                self.finishes.fetch_add(1, Ordering::SeqCst);
            }
        }

        let started = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let applied = Arc::new(Mutex::new(Vec::new()));
        let resizes = Arc::new(AtomicUsize::new(0));
        let finishes = Arc::new(AtomicUsize::new(0));

        let s_started = started.clone();
        let s_release = release.clone();
        let s_applied = applied.clone();
        let s_resizes = resizes.clone();
        let s_finishes = finishes.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SECOND, move |_| BlockingSink {
            started: s_started.clone(),
            release: s_release.clone(),
            applied: s_applied.clone(),
            resizes: s_resizes.clone(),
            finishes: s_finishes.clone(),
        }));

        let mut win1 = FrameWrites::new(pool.clone());
        win1.track(IRect::new(0, 0, 100, 100));
        let mut win2 = FrameWrites::new(pool.clone());
        win2.track(IRect::new(0, 0, 100, 100));

        // First write narrows and moves (position then resize), blocking inside
        // set_position while in flight.
        win1.place(Some(1), || (), IRect::new(50, 0, 130, 100));
        started.wait();

        // Queue a second write on another window while the first is in flight.
        win2.reposition(Some(1), || (), Origin::new(250, 0));

        // Release the blocked AX call only once abort_and_finish has latched
        // cancellation on the pool, so ordering never depends on a timer.
        let p = pool.clone();
        let r = release.clone();
        let releaser = std::thread::spawn(move || {
            while !p.is_aborted() {
                std::thread::yield_now();
            }
            r.wait();
        });

        assert!(pool.abort_and_finish(SECOND));
        releaser.join().expect("releaser joined");

        // Only the already in-flight set_position ran: the follow-up set_size
        // on win1 and the queued write on win2 were both skipped.
        assert_eq!(*lock(&applied), vec![Origin::new(50, 0)]);
        assert_eq!(resizes.load(Ordering::SeqCst), 0);
        // Active sink still finished so AXEnhancedUserInterface is restored.
        assert_eq!(finishes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn abort_after_offscreen_staging_unwinds_to_starting_origin() {
        struct StagingAbortSink {
            started: Arc<std::sync::Barrier>,
            release: Arc<std::sync::Barrier>,
            positions: Arc<Mutex<Vec<Origin>>>,
            restores: Arc<Mutex<Vec<Origin>>>,
            resizes: Arc<AtomicUsize>,
            finishes: Arc<AtomicUsize>,
        }

        impl WriteSink for StagingAbortSink {
            type Window = ();

            fn set_position(&mut self, (): &(), origin: Origin) {
                lock(&self.positions).push(origin);
                self.started.wait();
                self.release.wait();
            }

            fn restore_position(&mut self, (): &(), origin: Origin) {
                lock(&self.restores).push(origin);
            }

            fn set_size(&mut self, (): &(), _size: Size) {
                self.resizes.fetch_add(1, Ordering::SeqCst);
            }

            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                // Report partial width growth (100 -> 140 < target 200) so
                // resize_until stages the window offscreen left by 60 pt.
                Some(IRect::new(50, 0, 190, 100))
            }

            fn raise(&mut self, (): &()) {}

            fn finish(&mut self) {
                self.finishes.fetch_add(1, Ordering::SeqCst);
            }
        }

        let started = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let positions = Arc::new(Mutex::new(Vec::new()));
        let restores = Arc::new(Mutex::new(Vec::new()));
        let resizes = Arc::new(AtomicUsize::new(0));
        let finishes = Arc::new(AtomicUsize::new(0));

        let s_started = started.clone();
        let s_release = release.clone();
        let s_positions = positions.clone();
        let s_restores = restores.clone();
        let s_resizes = resizes.clone();
        let s_finishes = finishes.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SECOND, move |_| {
            StagingAbortSink {
                started: s_started.clone(),
                release: s_release.clone(),
                positions: s_positions.clone(),
                restores: s_restores.clone(),
                resizes: s_resizes.clone(),
                finishes: s_finishes.clone(),
            }
        }));

        let mut win = FrameWrites::new(pool.clone());
        win.track(IRect::new(50, 0, 150, 100));
        // Grow width from 100 -> 200 so resize_until stages offscreen at x = -10.
        win.resize(Some(1), || (), Size::new(200, 100));
        started.wait();

        let p = pool.clone();
        let r = release.clone();
        let releaser = std::thread::spawn(move || {
            while !p.is_aborted() {
                std::thread::yield_now();
            }
            r.wait();
        });

        assert!(pool.abort_and_finish(SECOND));
        releaser.join().expect("releaser joined");

        // Staging moved to x = -10, then abort skipped the retry set_size and
        // unwound back to the pre-staging origin (50, 0) via restore_position.
        assert_eq!(*lock(&positions), vec![Origin::new(-10, 0)]);
        assert_eq!(*lock(&restores), vec![Origin::new(50, 0)]);
        assert_eq!(resizes.load(Ordering::SeqCst), 1);
        assert_eq!(finishes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn abort_latches_pool_and_rejects_new_writers_raises_and_inline_writes() {
        struct CountingSink {
            calls: Arc<AtomicUsize>,
        }

        impl WriteSink for CountingSink {
            type Window = ();

            fn set_position(&mut self, (): &(), _origin: Origin) {
                self.calls.fetch_add(1, Ordering::SeqCst);
            }

            fn set_size(&mut self, (): &(), _size: Size) {
                self.calls.fetch_add(1, Ordering::SeqCst);
            }

            fn read_frame(&mut self, (): &()) -> Option<IRect> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                None
            }

            fn raise(&mut self, (): &()) {
                self.calls.fetch_add(1, Ordering::SeqCst);
            }

            fn finish(&mut self) {
                self.calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let pool = Arc::new(WindowWriters::new(SECOND, SECOND, move |_| CountingSink {
            calls: c.clone(),
        }));

        assert!(pool.abort_and_finish(Duration::ZERO));
        assert!(pool.is_aborted());

        // New pid writer, raise, question, and inline fallbacks must all be
        // rejected once shutdown is latched.
        let mut win = FrameWrites::new(pool.clone());
        win.track(IRect::new(0, 0, 100, 100));
        win.reposition(Some(42), || (), Origin::new(200, 0));
        win.reposition(None, || (), Origin::new(300, 0));
        pool.raise(99, ());
        pool.raise_inline(Some(99), &());
        let question_ran = Arc::new(AtomicBool::new(false));
        let q = question_ran.clone();
        let answer = pool.ask(77, move || {
            q.store(true, Ordering::SeqCst);
            123
        });
        assert!(!pool.wait_briefly(77, &answer));
        assert!(answer.take().is_none());

        assert_eq!(pool.writers(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!question_ran.load(Ordering::SeqCst));
    }
}
