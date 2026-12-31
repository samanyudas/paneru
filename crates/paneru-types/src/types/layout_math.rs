//! Pure layout geometry and sizing arithmetic shared by `paneru-engine` and
//! bounded formal proofs (`#[cfg(kani)]`).
//!
//! Keeping this module dependency-free lets standalone Kani/CBMC verify every
//! height-packing, overlap, column-width, and pixel-rounding helper across
//! extreme `i32` / `f64` inputs without building Bevy or macOS frameworks.

/// Clamps an `i64` into `i32`'s range without truncating or relying on `as`.
#[inline]
fn clamp_i64_to_i32(value: i64) -> i32 {
    let clamped = value.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    i32::try_from(clamped).unwrap_or(if clamped < 0 { i32::MIN } else { i32::MAX })
}

/// Computes `(numerator / divisor, numerator % divisor)` for `numerator >= 0`
/// and `divisor >= 1`, specializing powers of two so small stacks avoid
/// general 64-bit division.
#[inline]
fn div_rem_nonneg(numerator: i64, divisor: i64) -> (i64, i64) {
    match divisor {
        1 => (numerator, 0),
        2 => (numerator >> 1, numerator & 1),
        4 => (numerator >> 2, numerator & 3),
        d => (numerator / d, numerator % d),
    }
}

/// Exact checked multiplication specializing small non-negative multipliers
/// (`0..=4`) to additions.
#[inline]
fn checked_mul_small(value: i64, factor: i64) -> Option<i64> {
    match factor {
        0 => Some(0),
        1 => Some(value),
        2 => value.checked_add(value),
        3 => value.checked_add(value)?.checked_add(value),
        4 => {
            let twice = value.checked_add(value)?;
            twice.checked_add(twice)
        }
        other => value.checked_mul(other),
    }
}

/// Converts a floating-point pixel measurement into whole pixels.
///
/// Rounds rather than truncates, since truncating biases every derived
/// coordinate by up to a pixel and those errors compound through downstream
/// layout math. Non-finite inputs map deterministically (`NaN -> 0`,
/// `+inf -> i32::MAX`, `-inf -> i32::MIN`), and finite inputs are clamped to
/// `i32`'s range before casting so the cast cannot truncate.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "finite values are rounded and clamped to i32's range before casting"
)]
pub fn round_px(value: f64) -> i32 {
    if !value.is_finite() {
        return if value.is_nan() {
            0
        } else if value.is_sign_positive() {
            i32::MAX
        } else {
            i32::MIN
        };
    }
    value
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Expresses `length` as a share of `viewport`, clamping non-positive viewports
/// to `1` so the result is always finite.
#[must_use]
pub fn viewport_share_of(length: i32, viewport: i32) -> f64 {
    f64::from(length) / f64::from(viewport.max(1))
}

/// Scales a viewport `share` back into whole pixels for `viewport`.
#[must_use]
pub fn viewport_share_of_viewport(share: f64, viewport: i32) -> i32 {
    if !share.is_finite() {
        return if share.is_nan() || viewport == 0 {
            0
        } else if share.is_sign_positive() == (viewport > 0) {
            i32::MAX
        } else {
            i32::MIN
        };
    }
    round_px(share * f64::from(viewport))
}

/// How many windows a stack may hold in a column `column_height` tall: the
/// configured limit (when set), capped at how many fit at `min_window_height`,
/// and never below one.
#[must_use]
pub fn effective_stack_limit_count(
    configured: Option<usize>,
    column_height: i32,
    min_window_height: i32,
) -> usize {
    let fit = if min_window_height <= 0 || column_height < min_window_height {
        1
    } else {
        usize::try_from(column_height / min_window_height)
            .unwrap_or(1)
            .max(1)
    };
    match configured {
        Some(count) => count.max(1).min(fit),
        None => fit,
    }
}

/// Caps `width` at `viewport_width` when `viewport_width > 0` and the column
/// has not opted into an oversized width.
#[must_use]
pub fn clamp_column_base_width(width: i32, viewport_width: i32, allow_oversized: bool) -> i32 {
    if viewport_width > 0 && !allow_oversized {
        width.min(viewport_width)
    } else {
        width
    }
}

/// Pure width-sizing summary for one rendered item inside a stacked column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackMemberWidth {
    /// Current width of the item's top window.
    pub top_width: i32,
    /// Optional maximum width cap of the item's top window.
    pub top_max: Option<i32>,
    /// Maximum minimum-width constraint across all windows in the item.
    pub min_width: Option<i32>,
    /// Whether any window in the item opted into oversized widths.
    pub allow_oversized: bool,
}

/// Effective width of a single-window or fullscreen column.
#[must_use]
pub fn resolve_single_column_width(
    width: i32,
    min_width: Option<i32>,
    max_width: Option<i32>,
    viewport_width: i32,
    allow_oversized: bool,
    is_fullscreen: bool,
) -> i32 {
    let cap = if is_fullscreen { 0 } else { viewport_width };
    let base = clamp_column_base_width(width, cap, allow_oversized);
    let col_w = base.max(min_width.unwrap_or(0));
    max_width.map_or(col_w, |max| max.min(col_w))
}

/// Effective width of a native-tab column.
#[must_use]
pub fn resolve_tabs_column_width(
    top_width: i32,
    top_max: Option<i32>,
    member_mins: &[Option<i32>],
    any_oversized: bool,
    viewport_width: i32,
) -> i32 {
    let mut col_w = clamp_column_base_width(top_width, viewport_width, any_oversized);
    let mut i = 0;
    while i < member_mins.len() {
        if let Some(min) = member_mins[i] {
            col_w = col_w.max(min);
        }
        i += 1;
    }
    top_max.map_or(col_w, |max| max.min(col_w))
}

/// Shared column width for a stack of rendered members: the first member not
/// pinned at its maximum sets the base (falling back to the first member),
/// clamped to `viewport_width` unless oversized, then widened to satisfy every
/// member's minimum width.
#[must_use]
pub fn resolve_stack_column_width(
    members: &[StackMemberWidth],
    viewport_width: i32,
) -> Option<i32> {
    if members.is_empty() {
        return None;
    }
    let mut owner_idx = 0;
    let mut i = 0;
    while i < members.len() {
        let member = members[i];
        if member.top_max.is_none_or(|max| member.top_width < max) {
            owner_idx = i;
            break;
        }
        i += 1;
    }
    let owner = members[owner_idx];
    let mut col_w = clamp_column_base_width(owner.top_width, viewport_width, owner.allow_oversized);
    let mut j = 0;
    while j < members.len() {
        if let Some(min_w) = members[j].min_width {
            col_w = col_w.max(min_w);
        }
        j += 1;
    }
    Some(col_w)
}

/// Effective horizontal footprint of a stacked column after applying each
/// rendered member's maximum width cap to the shared column width.
#[must_use]
pub fn resolve_stack_effective_width(
    members: &[StackMemberWidth],
    viewport_width: i32,
) -> Option<i32> {
    let col_w = resolve_stack_column_width(members, viewport_width)?;
    let mut widest = members[0].top_max.map_or(col_w, |max| max.min(col_w));
    let mut i = 1;
    while i < members.len() {
        let capped = members[i].top_max.map_or(col_w, |max| max.min(col_w));
        widest = widest.max(capped);
        i += 1;
    }
    Some(widest)
}

/// Allocation-free core of [`binpack_heights`]. Writes packed heights into
/// `output` (which must have length `heights.len()`) and returns `true` on
/// success or `false` when the inputs are invalid or cannot fit at
/// `min_height`.
#[must_use]
pub fn binpack_heights_into(
    heights: &[i32],
    min_height: i32,
    total_height: i32,
    output: &mut [i32],
) -> bool {
    if output.len() != heights.len() {
        return false;
    }
    if heights.is_empty() {
        return true;
    }
    if total_height <= 0 || min_height <= 0 {
        return false;
    }
    let mut check = 0;
    while check < heights.len() {
        if heights[check] <= 0 {
            return false;
        }
        check += 1;
    }
    let mut count = heights.len();
    let mut done = false;

    while !done {
        let mut idx = 0;
        let mut remaining = total_height;
        let mut failed = false;
        while idx < count && !failed {
            let remaining_windows = heights.len() - idx;
            let needed = i64::try_from(remaining_windows)
                .ok()
                .and_then(|n| checked_mul_small(i64::from(min_height), n));

            if heights[idx] < remaining {
                if idx + 1 == count {
                    output[idx] = remaining;
                } else {
                    output[idx] = heights[idx];
                }
                remaining -= heights[idx];
                idx += 1;
            } else if needed.is_some_and(|n| i64::from(remaining) >= n) {
                output[idx] = remaining;
                remaining = 0;
                idx += 1;
            } else {
                failed = true;
            }
        }

        if failed {
            count -= 1;
        } else {
            done = true;
        }
    }

    let remaining = heights.len() - count;
    if remaining > 0 {
        if count == 0 {
            return false;
        }
        count -= 1;
        let prefix_len = count;
        let mut sum = 0_i64;
        let mut i = 0;
        while i < prefix_len {
            sum += i64::from(output[i]);
            i += 1;
        }
        let Some(slots) = i64::try_from(remaining).ok().and_then(|r| r.checked_add(1)) else {
            return false;
        };
        let leftover = i64::from(total_height) - sum;
        // Distribute remainder pixels (+1 px to the first `rem` slots) so
        // equalized slots fill `total_height` exactly without overshooting.
        let (avg_height, mut rem) = div_rem_nonneg(leftover, slots);
        if avg_height < i64::from(min_height) {
            return false;
        }

        while count < heights.len() {
            let extra = i64::from(rem > 0);
            rem -= extra;
            output[count] = clamp_i64_to_i32(avg_height + extra);
            count += 1;
        }
    }

    true
}

/// Packs positive window `heights` into `total_height`, equalizing any tail
/// that would otherwise fall below `min_height` and distributing remainder
/// pixels so the returned heights sum to `total_height` exactly.
#[must_use]
pub fn binpack_heights(heights: &[i32], min_height: i32, total_height: i32) -> Option<Vec<i32>> {
    let mut output = vec![0_i32; heights.len()];
    if binpack_heights_into(heights, min_height, total_height, &mut output) {
        Some(output)
    } else {
        None
    }
}

/// Where one window of a column sits: its distance from the column's top and
/// its height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub y: i32,
    pub height: i32,
}

/// Allocation-free core of [`stacked_rows`]. Fills `out[..n]` where
/// `n = heights.len().min(out.len())`.
pub fn stacked_rows_into(heights: &[i32], out: &mut [Row]) {
    let len = heights.len().min(out.len());
    let mut y = 0_i32;
    let mut i = 0;
    while i < len {
        let height = heights[i];
        out[i] = Row { y, height };
        y = y.saturating_add(height);
        i += 1;
    }
}

/// Rows for windows that fit, each starting where the one above ends.
#[must_use]
pub fn stacked_rows(heights: &[i32]) -> Vec<Row> {
    let mut rows = vec![Row { y: 0, height: 0 }; heights.len()];
    stacked_rows_into(heights, &mut rows);
    rows
}

/// Allocation-free core of [`even_heights`], splitting `total` across `out`.
pub fn even_heights_into(total: i32, out: &mut [i32]) {
    let Some(rest) = out.len().checked_sub(1) else {
        return;
    };
    let count_i64 = i64::try_from(out.len()).unwrap_or(i64::MAX);
    let rest_i64 = count_i64 - 1;
    let total_i64 = i64::from(total);
    let share_i64 = total_i64 / count_i64;
    let last_i64 = total_i64 - share_i64 * rest_i64;
    let share = clamp_i64_to_i32(share_i64);
    let mut i = 0;
    while i < rest {
        out[i] = share;
        i += 1;
    }
    out[rest] = clamp_i64_to_i32(last_i64);
}

/// `total` split into `count` heights, the last taking the rounding.
#[must_use]
pub fn even_heights(count: usize, total: i32) -> Vec<i32> {
    let mut heights = vec![0_i32; count];
    even_heights_into(total, &mut heights);
    heights
}

/// Allocation-free core of [`overlapping_rows`]. `latest_scratch` and `out`
/// must each be at least `floors.len()` long; extra elements are untouched.
pub fn overlapping_rows_into(
    column_height: i32,
    floors: &[i32],
    top_bars: &[i32],
    latest_scratch: &mut [i64],
    out: &mut [Row],
) {
    let len = floors.len().min(latest_scratch.len()).min(out.len());
    let Some(last) = len.checked_sub(1) else {
        return;
    };
    let bar_at = |index: usize| {
        if index < top_bars.len() {
            i64::from(top_bars[index])
        } else {
            0_i64
        }
    };
    let column_h = i64::from(column_height);
    let mut upper_bars = 0_i64;
    let mut idx = 0;
    while idx < last {
        upper_bars = upper_bars.saturating_add(bar_at(idx));
        idx += 1;
    }
    let leftover = column_h
        .saturating_sub(i64::from(floors[last]))
        .saturating_sub(upper_bars)
        .max(0);
    let upper_count = i64::try_from(last).unwrap_or(i64::MAX).max(1);
    let (share, remainder) = div_rem_nonneg(leftover, upper_count);

    let mut i = 0;
    while i < len {
        latest_scratch[i] = column_h.saturating_sub(i64::from(floors[i]));
        i += 1;
    }
    let mut rev = last;
    while rev > 0 {
        rev -= 1;
        let shifted = latest_scratch[rev + 1].saturating_sub(bar_at(rev));
        latest_scratch[rev] = latest_scratch[rev].min(shifted);
    }

    // Where the even share would put the next window, and where the top bar of
    // the window above lets it start at the earliest.
    let (mut target, mut earliest) = (0_i64, 0_i64);
    let mut index = 0;
    while index < len {
        let floor = floors[index];
        let y = earliest.max(target.min(latest_scratch[index]));
        let height = i64::from(floor).max(column_h.saturating_sub(y));
        out[index] = Row {
            y: clamp_i64_to_i32(y),
            height: clamp_i64_to_i32(height),
        };
        let bar = bar_at(index);
        let extra = share.saturating_add(i64::from(
            i64::try_from(index).unwrap_or(i64::MAX) < remainder,
        ));
        target = target.saturating_add(bar).saturating_add(extra);
        earliest = y.saturating_add(bar);
        index += 1;
    }
}

/// Rows for a stack whose `floors` (each window's minimum height, at least
/// `MIN_WINDOW_HEIGHT`) exceed `column_height`.
///
/// Each lower window overlaps the window above it, but only below that
/// window's top bar, given by `top_bars`. The last window ends at the column
/// bottom, and the space it leaves above is shared evenly between the upper
/// windows' visible strips. A window starts no lower than lets it fit above the
/// column bottom at its floor. A window extends past the bottom only when the
/// top bars above it and its own floor exceed the column.
///
/// Every window reaches down to the column bottom, so the focused window,
/// raised in front of the stack, shows as much of itself as the column holds.
/// The rows do not depend on focus: focus changes only the window order.
#[must_use]
pub fn overlapping_rows(column_height: i32, floors: &[i32], top_bars: &[i32]) -> Vec<Row> {
    let mut latest = vec![0_i64; floors.len()];
    let mut rows = vec![Row { y: 0, height: 0 }; floors.len()];
    overlapping_rows_into(column_height, floors, top_bars, &mut latest, &mut rows);
    rows
}

/// Raises every stacked height below its window's minimum to that minimum,
/// and takes the extra from the tallest of the other windows first, none going
/// below its own minimum or `floor`. Windows that give end up level, so a
/// window with a smaller minimum keeps an even share. Minimums that cannot all
/// fit are left for [`overlapping_rows`], which the layout uses instead.
pub fn hold_minimum_heights(heights: &mut [i32], minimums: &[i32], floor: i32, total: i32) {
    let shared = heights.len().min(minimums.len());
    let mut init = 0;
    while init < shared {
        heights[init] = heights[init].max(minimums[init]);
        init += 1;
    }
    let floor_at = |index: usize| {
        if index < minimums.len() {
            i64::from(minimums[index].max(floor))
        } else {
            i64::from(floor)
        }
    };
    let mut sum = 0_i64;
    let mut sum_i = 0;
    while sum_i < heights.len() {
        sum = sum.saturating_add(i64::from(heights[sum_i]));
        sum_i += 1;
    }
    let mut excess = sum.saturating_sub(i64::from(total));
    // Water-fill from the tallest windows down in O(k^2) steps (bit-identical to subtracting
    // 1 px at a time from the tallest eligible window, tie-breaking by lowest index).
    while excess > 0 {
        let mut max_h = i64::MIN;
        let mut second_h = i64::MIN;
        let mut count_max = 0_i64;
        let mut min_slack_at_max = i64::MAX;
        let mut index = 0;
        while index < heights.len() {
            let h = i64::from(heights[index]);
            let f = floor_at(index);
            if h > f {
                if h > max_h {
                    second_h = max_h;
                    max_h = h;
                    count_max = 1;
                    min_slack_at_max = h - f;
                } else if h == max_h {
                    count_max += 1;
                    min_slack_at_max = min_slack_at_max.min(h - f);
                } else if h > second_h {
                    second_h = h;
                }
            }
            index += 1;
        }
        if count_max == 0 {
            return;
        }
        let step_cap = if second_h == i64::MIN {
            min_slack_at_max
        } else {
            min_slack_at_max.min(max_h - second_h)
        };
        let full_layers = if count_max == 1 {
            excess.min(step_cap)
        } else if count_max == 2 {
            (excess >> 1).min(step_cap)
        } else if heights.len() <= 2 {
            return;
        } else {
            let (quotient, _) = div_rem_nonneg(excess, count_max);
            quotient.min(step_cap)
        };
        if full_layers > 0 {
            let mut upd = 0;
            while upd < heights.len() {
                let h = i64::from(heights[upd]);
                if h == max_h && h > floor_at(upd) {
                    heights[upd] = clamp_i64_to_i32(h - full_layers);
                }
                upd += 1;
            }
            if count_max == 1 {
                excess -= full_layers;
            } else if count_max == 2 {
                excess -= full_layers << 1;
            } else {
                excess -= checked_mul_small(full_layers, count_max).unwrap_or(excess);
            }
        } else {
            // Remaining excess < count_max: subtract 1 from the first `excess` tallest windows.
            let mut upd = 0;
            while upd < heights.len() && excess > 0 {
                let h = i64::from(heights[upd]);
                if h == max_h && h > floor_at(upd) {
                    heights[upd] = clamp_i64_to_i32(h - 1);
                    excess -= 1;
                }
                upd += 1;
            }
        }
    }
}

/// Caps each height at its window's maximum and gives the spare height evenly
/// to the windows without one, the last taking the rounding. With no such
/// window, the spare height stays empty below the last window.
pub fn hold_maximum_heights(heights: &mut [i32], maximums: &[Option<i32>]) {
    let mut spare = 0_i64;
    let shared = heights.len().min(maximums.len());
    let mut i = 0;
    while i < shared {
        if let Some(maximum) = maximums[i]
            && heights[i] > maximum
        {
            spare = spare.saturating_add(i64::from(heights[i]) - i64::from(maximum));
            heights[i] = maximum;
        }
        i += 1;
    }
    let mut taker_count = 0_usize;
    let mut j = 0;
    while j < heights.len() {
        let uncapped = j >= maximums.len() || maximums[j].is_none();
        if uncapped {
            taker_count += 1;
        }
        j += 1;
    }
    if spare == 0 || taker_count == 0 || taker_count >= heights.len() {
        return;
    }
    let (per_taker, rem) = if taker_count == 1 {
        (spare, 0)
    } else if taker_count == 2 {
        (spare >> 1, spare & 1)
    } else if heights.len() <= 3 {
        return;
    } else {
        div_rem_nonneg(spare, i64::try_from(taker_count).unwrap_or(i64::MAX))
    };
    let last_delta = per_taker + rem;
    let mut seen = 0_usize;
    let mut k = 0;
    while k < heights.len() {
        let uncapped = k >= maximums.len() || maximums[k].is_none();
        if uncapped {
            seen += 1;
            let delta = if seen == taker_count {
                last_delta
            } else {
                per_taker
            };
            heights[k] = clamp_i64_to_i32(i64::from(heights[k]).saturating_add(delta));
        }
        k += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_px_handles_non_finite_and_extreme_values() {
        assert_eq!(round_px(f64::NAN), 0);
        assert_eq!(round_px(f64::INFINITY), i32::MAX);
        assert_eq!(round_px(f64::NEG_INFINITY), i32::MIN);
        assert_eq!(round_px(1e30), i32::MAX);
        assert_eq!(round_px(-1e30), i32::MIN);
        assert_eq!(round_px(-0.0), 0);
        assert_eq!(round_px(42.5), 43);
        assert_eq!(round_px(-42.5), -43);
    }

    #[test]
    fn viewport_share_guards_non_positive_viewport_and_non_finite_share() {
        assert!(viewport_share_of(500, 0).is_finite());
        assert!(viewport_share_of(i32::MIN, i32::MIN).is_finite());
        assert_eq!(viewport_share_of_viewport(f64::NAN, 1920), 0);
        assert_eq!(viewport_share_of_viewport(f64::INFINITY, 1920), i32::MAX);
        assert_eq!(viewport_share_of_viewport(f64::INFINITY, 0), 0);
        assert_eq!(viewport_share_of_viewport(f64::INFINITY, -10), i32::MIN);
        assert_eq!(
            viewport_share_of_viewport(f64::NEG_INFINITY, 1920),
            i32::MIN
        );
        assert_eq!(viewport_share_of_viewport(f64::NEG_INFINITY, -10), i32::MAX);
    }

    #[test]
    fn effective_stack_limit_count_guards_zero_and_negative_min_height() {
        assert_eq!(effective_stack_limit_count(None, 1000, 0), 1);
        assert_eq!(effective_stack_limit_count(None, i32::MIN, -1), 1);
        assert_eq!(effective_stack_limit_count(Some(0), 1000, 200), 1);
        assert_eq!(effective_stack_limit_count(Some(3), 1000, 200), 3);
        assert_eq!(effective_stack_limit_count(Some(8), 1000, 200), 5);
        assert_eq!(effective_stack_limit_count(None, 1000, 200), 5);
    }

    #[test]
    fn binpack_heights_does_not_overflow_on_extreme_min_height() {
        assert_eq!(
            binpack_heights(&[100, 100], i32::MAX, 500),
            Some(vec![100, 400])
        );
        assert_eq!(binpack_heights(&[500, 500], i32::MAX, 500), None);
        assert_eq!(
            binpack_heights(&[i32::MAX, i32::MAX], i32::MAX, i32::MAX),
            None
        );
        assert_eq!(
            binpack_heights(&[100, 600, 600, 600], 200, 800),
            Some(vec![100, 234, 233, 233])
        );
    }

    #[test]
    fn stacked_rows_and_even_heights_survive_extremes() {
        let rows = stacked_rows(&[i32::MAX, 10]);
        assert_eq!(
            rows,
            vec![
                Row {
                    y: 0,
                    height: i32::MAX
                },
                Row {
                    y: i32::MAX,
                    height: 10
                },
            ]
        );
        assert_eq!(even_heights(0, 100), Vec::<i32>::new());
        assert_eq!(
            even_heights(3, i32::MIN)
                .iter()
                .map(|&h| i64::from(h))
                .sum::<i64>(),
            i64::from(i32::MIN)
        );
    }

    #[test]
    fn overlapping_rows_survives_extremes_and_short_top_bars() {
        let rows = overlapping_rows(i32::MIN, &[i32::MAX, i32::MAX], &[i32::MAX]);
        assert_eq!(rows.len(), 2);
        let empty = overlapping_rows(800, &[], &[]);
        assert_eq!(empty, Vec::<Row>::new());
    }

    #[test]
    fn hold_minimum_and_maximum_heights_survive_extremes_and_mismatched_slices() {
        let mut h = vec![i32::MAX, i32::MAX];
        hold_minimum_heights(&mut h, &[-1], -1, 100);
        assert_eq!(h.len(), 2);

        let mut h2 = vec![i32::MAX, i32::MAX];
        hold_maximum_heights(&mut h2, &[Some(-1)]);
        assert_eq!(h2, vec![-1, i32::MAX]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_len(max_len: usize) -> usize {
        let len: usize = kani::any();
        kani::assume(len <= max_len);
        len
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_div_rem_nonneg_fast_paths_match_plain_division() {
        let numerator: i64 = kani::any();
        kani::assume(numerator >= 0);
        for divisor in [1, 2, 4] {
            kani::assert(
                div_rem_nonneg(numerator, divisor) == (numerator / divisor, numerator % divisor),
                "the fast paths divide exactly like / and %",
            );
        }
    }

    /// Covers a fast path for any other small divisor. Symbolic 64-bit division
    /// is too slow to prove without bounds.
    #[kani::proof]
    fn verify_div_rem_nonneg_matches_plain_division_for_screen_sizes() {
        let numerator: i64 = kani::any();
        let divisor: i64 = kani::any();
        kani::assume((0..=16_384).contains(&numerator) && (1..=64).contains(&divisor));
        kani::assert(
            div_rem_nonneg(numerator, divisor) == (numerator / divisor, numerator % divisor),
            "every divisor divides exactly like / and %",
        );
    }

    #[kani::proof]
    fn verify_checked_mul_small_matches_checked_mul() {
        let value: i64 = kani::any();
        let factor: i64 = kani::any();
        kani::assert(
            checked_mul_small(value, factor) == value.checked_mul(factor),
            "the fast paths multiply and overflow exactly like checked_mul",
        );
    }

    #[kani::proof]
    fn verify_round_px_total_and_signed() {
        let value: f64 = kani::any();
        let px = round_px(value);
        if value.is_nan() {
            kani::assert(px == 0, "NaN maps to 0");
        } else if value.is_infinite() {
            if value.is_sign_positive() {
                kani::assert(px == i32::MAX, "+inf saturates to i32::MAX");
            } else {
                kani::assert(px == i32::MIN, "-inf saturates to i32::MIN");
            }
        } else if value >= 0.0 {
            kani::assert(px >= 0, "non-negative finite values round non-negative");
        } else {
            kani::assert(px <= 0, "negative finite values round non-positive");
        }
    }

    #[kani::proof]
    fn verify_viewport_share_finite_and_safe() {
        let length: i32 = kani::any();
        let viewport: i32 = kani::any();
        let target_viewport: i32 = kani::any();
        let share = viewport_share_of(length, viewport);
        kani::assert(share.is_finite(), "viewport_share_of is always finite");
        let _ = viewport_share_of_viewport(share, target_viewport);

        let arbitrary_share: f64 = kani::any();
        let _ = viewport_share_of_viewport(arbitrary_share, target_viewport);
    }

    #[kani::proof]
    fn verify_effective_stack_limit_count_bounds() {
        let configured: Option<usize> = kani::any();
        let column_height: i32 = kani::any();
        let min_window_height: i32 = kani::any();
        let limit = effective_stack_limit_count(configured, column_height, min_window_height);
        kani::assert(limit >= 1, "effective stack limit is never below 1");
        if let Some(n) = configured
            && n >= 1
        {
            kani::assert(limit <= n, "configured positive limit is never exceeded");
        }
        if min_window_height <= 0 || column_height < min_window_height {
            kani::assert(limit == 1, "invalid or narrow column collapses to 1");
        }
    }

    #[kani::proof]
    fn verify_effective_stack_limit_capacity_screen() {
        let configured: Option<usize> = kani::any();
        let column_height: i32 = kani::any();
        let min_window_height: i32 = kani::any();
        kani::assume((1..=16_384).contains(&column_height));
        kani::assume((1..=2_048).contains(&min_window_height));
        kani::assume(column_height >= min_window_height);

        let limit = effective_stack_limit_count(configured, column_height, min_window_height);
        kani::assert(limit >= 1, "limit >= 1");
        kani::assert(
            (limit as i32) * min_window_height <= column_height,
            "limit never exceeds how many windows fit in column_height",
        );
    }

    #[kani::proof]
    fn verify_clamp_and_single_column_width_bounds() {
        let width: i32 = kani::any();
        let min_width: Option<i32> = kani::any();
        let max_width: Option<i32> = kani::any();
        let viewport_width: i32 = kani::any();
        let allow_oversized: bool = kani::any();
        let is_fullscreen: bool = kani::any();

        let clamped = clamp_column_base_width(width, viewport_width, allow_oversized);
        if viewport_width > 0 && !allow_oversized {
            kani::assert(clamped <= viewport_width, "clamped base respects viewport");
            kani::assert(clamped <= width, "clamped base does not exceed input");
        } else {
            kani::assert(clamped == width, "unclamped base preserves input");
        }

        let resolved = resolve_single_column_width(
            width,
            min_width,
            max_width,
            viewport_width,
            allow_oversized,
            is_fullscreen,
        );
        if let Some(cap) = max_width {
            kani::assert(resolved <= cap, "single column width respects max cap");
        } else if let Some(floor) = min_width {
            kani::assert(resolved >= floor, "uncapped single column respects min");
        } else if viewport_width > 0 && !allow_oversized && !is_fullscreen {
            kani::assert(
                resolved <= viewport_width,
                "unconstrained non-oversized single column fits viewport",
            );
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_tabs_column_width_bounds() {
        let len = any_len(4);
        let raw_mins: [Option<i32>; 4] = kani::any();
        let mins = &raw_mins[..len];
        let top_width: i32 = kani::any();
        let top_max: Option<i32> = kani::any();
        let any_oversized: bool = kani::any();
        let viewport_width: i32 = kani::any();

        let resolved =
            resolve_tabs_column_width(top_width, top_max, mins, any_oversized, viewport_width);
        if let Some(cap) = top_max {
            kani::assert(resolved <= cap, "tabs width respects top max cap");
        } else {
            let mut i = 0;
            while i < len {
                if let Some(min) = mins[i] {
                    kani::assert(resolved >= min, "uncapped tabs width respects every min");
                }
                i += 1;
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_stack_column_width_bounds() {
        let len = any_len(4);
        let mut storage = [StackMemberWidth {
            top_width: 0,
            top_max: None,
            min_width: None,
            allow_oversized: false,
        }; 4];
        let mut init = 0;
        while init < len {
            storage[init] = StackMemberWidth {
                top_width: kani::any(),
                top_max: kani::any(),
                min_width: kani::any(),
                allow_oversized: kani::any(),
            };
            init += 1;
        }
        let members = &storage[..len];
        let viewport_width: i32 = kani::any();

        let col = resolve_stack_column_width(members, viewport_width);
        let eff = resolve_stack_effective_width(members, viewport_width);
        if members.is_empty() {
            kani::assert(col.is_none() && eff.is_none(), "empty stack has no width");
            return;
        }
        let Some(col_w) = col else {
            kani::assert(false, "non-empty stack yields column width");
            return;
        };
        let Some(eff_w) = eff else {
            kani::assert(false, "non-empty stack yields effective width");
            return;
        };
        kani::assert(eff_w <= col_w, "effective width never exceeds shared width");
        let mut any_uncapped = false;
        let mut i = 0;
        while i < len {
            if let Some(min_w) = members[i].min_width {
                kani::assert(col_w >= min_w, "shared width satisfies every min");
            }
            if members[i].top_max.is_none() {
                any_uncapped = true;
            }
            i += 1;
        }
        if any_uncapped {
            kani::assert(
                eff_w == col_w,
                "an uncapped member makes effective width equal shared width",
            );
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_binpack_heights_no_panic_and_conservation() {
        let len = any_len(2);
        let raw: [i32; 2] = [kani::any(), kani::any()];
        let heights = &raw[..len];
        let min_height: i32 = kani::any();
        let total_height: i32 = kani::any();
        let mut out_buf = [0_i32; 2];
        let ok = binpack_heights_into(heights, min_height, total_height, &mut out_buf[..len]);
        if heights.is_empty() {
            kani::assert(ok, "empty succeeds");
            return;
        }
        let mut any_non_pos = total_height <= 0 || min_height <= 0;
        let mut k = 0;
        while k < len {
            if heights[k] <= 0 {
                any_non_pos = true;
            }
            k += 1;
        }
        if any_non_pos {
            kani::assert(!ok, "non-positive inputs are rejected");
            return;
        }
        let guaranteed_feasible = (len == 1 && i64::from(total_height) >= i64::from(min_height))
            || (len == 2 && i64::from(total_height) >= 2 * i64::from(min_height));
        if guaranteed_feasible {
            kani::assert(ok, "feasible 1- or 2-window stack must pack successfully");
        }
        if ok {
            let mut sum = 0_i64;
            let mut i = 0;
            while i < len {
                kani::assert(out_buf[i] > 0, "packed heights remain strictly positive");
                sum += i64::from(out_buf[i]);
                i += 1;
            }
            kani::assert(
                sum == i64::from(total_height),
                "packed heights sum exactly to total_height",
            );
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn verify_binpack_heights_three_windows_conservation() {
        let raw: [i32; 3] = [kani::any(), kani::any(), kani::any()];
        let min_height: i32 = kani::any();
        let total_height: i32 = kani::any();
        kani::assume((1..=4_096).contains(&total_height));
        kani::assume((1..=2_048).contains(&min_height));
        kani::assume((1..=4_096).contains(&raw[0]));
        kani::assume((1..=4_096).contains(&raw[1]));
        kani::assume((1..=4_096).contains(&raw[2]));
        let mut out_buf = [0_i32; 3];
        let ok = binpack_heights_into(&raw, min_height, total_height, &mut out_buf);
        // Any 3-window stack where 3 * min_height fits is guaranteed feasible
        // both when window 0 leaves room for two min-height windows (prefix +
        // 2-window tail redistribution) and when window 0 reaches total_height
        // (full-stack 3-window redistribution).
        let fits_three_mins = i64::from(total_height) >= 3 * i64::from(min_height);
        let feasible_prefix = fits_three_mins
            && i64::from(raw[0]) <= i64::from(total_height) - 2 * i64::from(min_height);
        let feasible_full_stack = fits_three_mins && raw[0] >= total_height;
        if feasible_prefix || feasible_full_stack {
            kani::assert(
                ok,
                "feasible three-window stack (prefix or full-stack redistribution) must succeed",
            );
        }
        if ok {
            kani::assert(
                out_buf[0] > 0 && out_buf[1] > 0 && out_buf[2] > 0,
                "all three packed heights are positive",
            );
            kani::assert(
                i64::from(out_buf[0]) + i64::from(out_buf[1]) + i64::from(out_buf[2])
                    == i64::from(total_height),
                "three-window pack sums exactly to total_height",
            );
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_even_heights_no_panic_and_conservation() {
        let count = any_len(4);
        let total: i32 = kani::any();
        let mut out = [0_i32; 4];
        even_heights_into(total, &mut out[..count]);
        if count == 0 {
            return;
        }
        let mut sum = 0_i64;
        let mut i = 0;
        while i < count {
            sum += i64::from(out[i]);
            i += 1;
        }
        kani::assert(
            sum == i64::from(total),
            "even_heights sums exactly to total",
        );
        if total >= 0 {
            let first = out[0];
            let mut j = 0;
            while j + 1 < count {
                kani::assert(out[j] == first && out[j] >= 0, "leading shares equal >= 0");
                j += 1;
            }
            let last = out[count - 1];
            kani::assert(last >= first, "last takes non-negative remainder");
            kani::assert(
                i64::from(last) - i64::from(first) < i64::try_from(count).unwrap_or(i64::MAX),
                "remainder is strictly smaller than count",
            );
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_stacked_rows_no_panic_and_contiguous() {
        let len = any_len(4);
        let raw: [i32; 4] = kani::any();
        let heights = &raw[..len];
        let mut rows = [Row { y: 0, height: 0 }; 4];
        stacked_rows_into(heights, &mut rows[..len]);
        let mut all_screen_sized = true;
        let mut i = 0;
        while i < len {
            kani::assert(rows[i].height == heights[i], "row height preserved");
            if !(0..=10_000).contains(&heights[i]) {
                all_screen_sized = false;
            }
            i += 1;
        }
        if all_screen_sized && len > 0 {
            kani::assert(rows[0].y == 0, "first row starts at 0");
            let mut j = 0;
            while j + 1 < len {
                kani::assert(
                    rows[j + 1].y == rows[j].y + rows[j].height,
                    "adjacent stacked rows touch with no gap",
                );
                j += 1;
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_overlapping_rows_no_panic_unrestricted() {
        let floor_len = any_len(3);
        let bar_len = any_len(3);
        let raw_floors: [i32; 3] = kani::any();
        let raw_bars: [i32; 3] = kani::any();
        let column_height: i32 = kani::any();
        let mut latest = [0_i64; 3];
        let mut rows = [Row { y: 0, height: 0 }; 3];

        overlapping_rows_into(
            column_height,
            &raw_floors[..floor_len],
            &raw_bars[..bar_len],
            &mut latest[..floor_len],
            &mut rows[..floor_len],
        );
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_overlapping_rows_geometry_invariants() {
        let len = any_len(3);
        kani::assume(len >= 1);
        let column_height: i32 = kani::any();
        kani::assume((1..=16_384).contains(&column_height));
        let raw_floors: [i32; 3] = kani::any();
        let raw_bars: [i32; 3] = kani::any();
        let mut init = 0;
        while init < len {
            kani::assume((1..=16_384).contains(&raw_floors[init]));
            kani::assume((0..=512).contains(&raw_bars[init]));
            init += 1;
        }

        let floors = &raw_floors[..len];
        let top_bars = &raw_bars[..len];
        let mut latest = [0_i64; 3];
        let mut rows = [Row { y: 0, height: 0 }; 3];
        overlapping_rows_into(
            column_height,
            floors,
            top_bars,
            &mut latest[..len],
            &mut rows[..len],
        );
        kani::assert(rows[0].y == 0, "first overlapping row starts at top");
        let mut i = 0;
        while i < len {
            kani::assert(rows[i].height >= floors[i], "row respects floor height");
            kani::assert(
                i64::from(rows[i].y) + i64::from(rows[i].height) >= i64::from(column_height),
                "every overlapping row reaches column bottom",
            );
            if i + 1 < len {
                kani::assert(
                    i64::from(rows[i + 1].y) >= i64::from(rows[i].y) + i64::from(top_bars[i]),
                    "lower window never covers upper window's top bar",
                );
            }
            i += 1;
        }
    }

    #[kani::proof]
    #[kani::unwind(3)]
    fn verify_hold_minimum_heights_no_panic_unrestricted() {
        let h_len = any_len(1);
        let m_len = any_len(2);
        let mut raw_h: [i32; 1] = [kani::any()];
        let raw_m: [i32; 2] = [kani::any(), kani::any()];
        let floor: i32 = kani::any();
        let total: i32 = kani::any();

        let mins = &raw_m[..m_len];
        if h_len == 0 {
            hold_minimum_heights(&mut [], mins, floor, total);
        } else {
            hold_minimum_heights(&mut raw_h, mins, floor, total);
        }
        if h_len == 1 && m_len >= 1 {
            kani::assert(raw_h[0] >= raw_m[0], "window ends at or above its minimum");
        }
    }

    #[kani::proof]
    #[kani::unwind(3)]
    fn verify_hold_minimum_heights_conservation_tied_pair() {
        let h_val: i32 = kani::any();
        let m0: i32 = kani::any();
        let m1: i32 = kani::any();
        let floor: i32 = kani::any();
        let total: i32 = kani::any();
        kani::assume((0..=4_096).contains(&h_val));
        kani::assume((0..=4_096).contains(&m0));
        kani::assume((0..=4_096).contains(&m1));
        kani::assume((0..=1_024).contains(&floor));
        kani::assume((1..=8_192).contains(&total));
        let mut raw_h = [h_val, h_val];
        let raw_m = [m0, m1];
        let r0 = h_val.max(m0);
        let r1 = h_val.max(m1);
        let raised_sum = i64::from(r0) + i64::from(r1);
        let floor_sum = i64::from(m0.max(floor)) + i64::from(m1.max(floor));

        hold_minimum_heights(&mut raw_h, &raw_m, floor, total);
        kani::assert(
            raw_h[0] >= m0 && raw_h[1] >= m1,
            "both windows stay >= minimum",
        );
        if raised_sum >= i64::from(total) && floor_sum <= i64::from(total) {
            kani::assert(
                i64::from(raw_h[0]) + i64::from(raw_h[1]) == i64::from(total),
                "feasible tied-pair redistribution conserves total exactly",
            );
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_hold_maximum_heights_no_panic_and_bounds() {
        let h_len = any_len(3);
        let m_len = any_len(3);
        let mut raw_h: [i32; 3] = [kani::any(), kani::any(), kani::any()];
        let raw_m: [Option<i32>; 3] = [kani::any(), kani::any(), kani::any()];

        let caps = &raw_m[..m_len];
        match h_len {
            0 => hold_maximum_heights(&mut [], caps),
            1 => hold_maximum_heights(&mut raw_h[..1], caps),
            2 => hold_maximum_heights(&mut raw_h[..2], caps),
            _ => hold_maximum_heights(&mut raw_h, caps),
        }
        let shared = h_len.min(m_len);
        let mut i = 0;
        while i < shared {
            if let Some(cap) = raw_m[i] {
                kani::assert(raw_h[i] <= cap, "capped window stays at or below maximum");
            }
            i += 1;
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_hold_maximum_heights_conservation_one_taker() {
        let mut raw_h: [i32; 3] = [kani::any(), kani::any(), kani::any()];
        let c0: i32 = kani::any();
        let c1: i32 = kani::any();
        kani::assume((0..=16_384).contains(&raw_h[0]));
        kani::assume((0..=16_384).contains(&raw_h[1]));
        kani::assume((0..=16_384).contains(&raw_h[2]));
        kani::assume((0..=16_384).contains(&c0));
        kani::assume((0..=16_384).contains(&c1));
        let raw_m = [Some(c0), Some(c1), None];
        let initial_sum = i64::from(raw_h[0]) + i64::from(raw_h[1]) + i64::from(raw_h[2]);

        hold_maximum_heights(&mut raw_h, &raw_m);
        kani::assert(
            raw_h[0] <= c0 && raw_h[1] <= c1,
            "capped windows respect caps",
        );
        let final_sum = i64::from(raw_h[0]) + i64::from(raw_h[1]) + i64::from(raw_h[2]);
        kani::assert(
            final_sum == initial_sum,
            "spare height transfers cleanly to the single uncapped taker",
        );
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn verify_hold_maximum_heights_conservation_two_takers() {
        let mut raw_h: [i32; 3] = [kani::any(), kani::any(), kani::any()];
        let c0: i32 = kani::any();
        kani::assume((0..=16_384).contains(&raw_h[0]));
        kani::assume((0..=16_384).contains(&raw_h[1]));
        kani::assume((0..=16_384).contains(&raw_h[2]));
        kani::assume((0..=16_384).contains(&c0));
        let raw_m = [Some(c0), None, None];
        let initial_sum = i64::from(raw_h[0]) + i64::from(raw_h[1]) + i64::from(raw_h[2]);

        hold_maximum_heights(&mut raw_h, &raw_m);
        kani::assert(raw_h[0] <= c0, "capped window respects cap");
        let final_sum = i64::from(raw_h[0]) + i64::from(raw_h[1]) + i64::from(raw_h[2]);
        kani::assert(
            final_sum == initial_sum,
            "spare height splits cleanly across two uncapped takers",
        );
    }
}
