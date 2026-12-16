#![no_main]

use libfuzzer_sys::fuzz_target;
use paneru_types::types::argv::parse_command;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let tokens: Vec<&str> = text.split('\0').collect();
    if let Ok(cmd) = parse_command(&tokens)
        && let Some(argv) = cmd.to_argv()
    {
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let reparsed = parse_command(&refs).expect("canonical to_argv must always reparse");
        assert_eq!(reparsed, cmd);
    }
});
