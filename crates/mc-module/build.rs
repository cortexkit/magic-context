use cortexkit_windows_program_info::{embed, module_name, Program};

/// On Windows the Task Manager, the list of programs that start at login and
/// the firewall's question show the name inside the file. Elsewhere this does
/// nothing.
fn main() {
    embed(&Program {
        file: "ck-mc",
        description: module_name("magic-context"),
        version: env!("CARGO_PKG_VERSION"),
    });
}
