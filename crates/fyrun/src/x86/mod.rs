#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod boot_console;
pub(crate) mod boot_control;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod boot_run;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) mod boot_session;
pub(crate) mod boot_window;
mod devices;
pub(crate) mod q35_args;
mod q35_plugin;
pub(crate) mod q35_run;
pub(crate) mod snapshot;
