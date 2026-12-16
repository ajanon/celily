mod r#async;
mod sync;

use std::process::Command;

pub use r#async::AsyncCommandExt;
pub use sync::*;

/// Build a backtick-quoted, space-joined representation of a Command's
/// program and arguments, e.g. `` `lxc start my-instance` ``.
fn argv_string(cmd: &Command) -> String {
    let argv: Vec<_> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|a| a.to_string_lossy())
        .collect();
    format!("`{}`", argv.join(" "))
}
