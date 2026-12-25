#![cfg(windows)]

use cortexkit_windows_program_info::{check_program, module_name, Program};

/// Without this, nobody would notice when `build.rs` stops writing the
/// information: the program builds and runs all the same.
#[test]
fn windows_shows_the_programs_name_version_and_icon() {
    check_program(
        env!("CARGO_BIN_EXE_ck-mc").as_ref(),
        &Program {
            file: "ck-mc",
            description: module_name("magic-context"),
            version: env!("CARGO_PKG_VERSION"),
        },
    )
    .unwrap_or_else(|wrong| panic!("{wrong}"));
}
