//! First start after a file restore, and the read-only inventory before one.

mod dreams;
mod here;
mod keep;
pub(crate) use keep::space::available as available_disk_bytes;
mod keeper;
mod notices;
mod read_only;
mod routes;
mod stand_in;
mod startup;
mod undone;
mod wrapups;

pub(crate) use keep::Notice as CarryNotice;

pub use here::cli;
pub use keep::run::{ask, Answer, Confirmed};
pub(crate) use routes::{local_installer_route, HereRoutes};
pub use stand_in::StandIn;
#[cfg(feature = "managed-settings")]
pub use startup::installed_task_kinds;
pub(crate) use startup::Stopped;
pub use startup::{open, pending, Pending};
pub(crate) use undone::settle as settle_undone;
pub(crate) use wrapups::{stop as stop_saved_wrapups, REASON as WRAPUP_STOP_REASON};

#[cfg(test)]
mod startup_tests;
#[cfg(test)]
mod undone_tests;
#[cfg(test)]
pub(crate) fn open_at_test(
    context: &std::path::Path,
    sessions: std::path::PathBuf,
    now: i64,
) -> Result<(crate::context_db::ContextDb, crate::store::Store), String> {
    startup::open_at(context, || Ok(sessions), crate::MODULE_ID, || now, |_| ())
}
#[cfg(test)]
mod here_tests;
#[cfg(test)]
mod keeper_tests;
#[cfg(test)]
mod notice_tests;
