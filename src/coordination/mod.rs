mod broker;
pub(crate) mod path;
pub(crate) mod protocol;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
#[allow(dead_code)]
mod windows;

#[cfg(unix)]
type Host = unix::Host;
#[cfg(windows)]
type Host = windows::Listener;
#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Stream = windows::Stream;
