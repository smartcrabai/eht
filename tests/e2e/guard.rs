//! No scene runs with a way to the outside world.
//!
//! The test binary starts itself again inside a sandbox, then checks that the
//! sandbox works before it runs anything:
//!
//! - Linux: new user, network, PID and mount namespaces (`unshare`). The network
//!   namespace holds only a loopback interface. The PID namespace ends every
//!   process a scene started when the test binary ends.
//! - macOS: `sandbox-exec` with a profile that denies all network except
//!   loopback and Unix sockets, and writes to the real home directory other than
//!   the build directory.

use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

/// Set in the sandboxed run. It only stops a second `unshare`; the sandbox is
/// checked whatever it says.
const INSIDE: &str = "EHT_E2E_INSIDE_SANDBOX";

/// An address of TEST-NET-1 (RFC 5737): nothing answers there, so even a broken
/// sandbox sends nothing to anyone.
pub const OUTSIDE: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 80);

/// Return inside a verified sandbox, or end the process.
pub fn enter() {
    if std::env::var_os(INSIDE).is_none() {
        let error = sandboxed().env(INSIDE, "1").exec();
        panic!("e2e: could not start the network sandbox: {error}");
    }
    if cfg!(target_os = "linux") {
        loopback_up();
    }
    if let Err(why) = check() {
        eprintln!("e2e: the network sandbox does not hold, so nothing is run: {why}");
        std::process::exit(1);
    }
}

fn myself() -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test binary path"));
    command.args(std::env::args_os().skip(1));
    command
}

#[cfg(target_os = "linux")]
fn sandboxed() -> Command {
    let exe = myself();
    let mut command = Command::new("unshare");
    command
        .args(["--user", "--map-root-user", "--net", "--pid", "--fork"])
        .args(["--mount-proc", "--kill-child", "--"])
        .arg(exe.get_program())
        .args(exe.get_args());
    command
}

#[cfg(target_os = "macos")]
fn sandboxed() -> Command {
    let home = std::env::var("HOME").expect("HOME");
    // Cargo's configuration can move the build away from `<repository>/target`,
    // where the screenshots go.
    let repo = env!("CARGO_MANIFEST_DIR");
    let build = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .parent()
        .expect("target directory")
        .display();
    let profile = format!(
        r#"(version 1)
(allow default)
(deny network*)
(allow network* (local unix-socket))
(allow network* (remote unix-socket))
(allow network-bind (local ip "localhost:*"))
(allow network-inbound (local ip "localhost:*"))
(allow network-outbound (remote ip "localhost:*"))
(allow process-exec (literal "/bin/ps") (with no-sandbox))
(deny file-write* (subpath "{home}"))
(allow file-write* (subpath "{repo}/target"))
(allow file-write* (subpath "{build}"))
"#
    );
    let exe = myself();
    let mut command = Command::new("sandbox-exec");
    command
        .args(["-p", &profile])
        .arg(exe.get_program())
        .args(exe.get_args());
    command
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sandboxed() -> Command {
    eprintln!("e2e: no network sandbox for this system, so nothing is run");
    std::process::exit(1);
}

/// A new network namespace has its loopback interface down.
#[cfg(target_os = "linux")]
fn loopback_up() {
    // SAFETY: a socket and two ioctls on a zeroed `ifreq` that names `lo`.
    unsafe {
        let socket = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        assert!(socket >= 0, "socket: {}", std::io::Error::last_os_error());
        let mut request: libc::ifreq = std::mem::zeroed();
        for (to, from) in request.ifr_name.iter_mut().zip(*b"lo") {
            *to = from.try_into().expect("ascii");
        }
        let got = libc::ioctl(socket, libc::SIOCGIFFLAGS as _, &mut request);
        assert!(
            got == 0,
            "SIOCGIFFLAGS: {}",
            std::io::Error::last_os_error()
        );
        request.ifr_ifru.ifru_flags |= libc::c_short::try_from(libc::IFF_UP).expect("flag");
        let set = libc::ioctl(socket, libc::SIOCSIFFLAGS as _, &request);
        assert!(
            set == 0,
            "SIOCSIFFLAGS: {}",
            std::io::Error::last_os_error()
        );
        libc::close(socket);
    }
}

#[cfg(not(target_os = "linux"))]
fn loopback_up() {}

/// That loopback works and nothing else does.
pub fn check() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let devices = std::fs::read_to_string("/proc/net/dev").map_err(|e| e.to_string())?;
        let others: Vec<&str> = devices
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(name, _)| name.trim())
            .filter(|name| *name != "lo")
            .collect();
        if !others.is_empty() {
            return Err(format!("network interfaces besides lo: {others:?}"));
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("loopback: {e}"))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    TcpStream::connect(address).map_err(|e| format!("loopback: {e}"))?;
    match TcpStream::connect_timeout(&OUTSIDE, Duration::from_secs(5)) {
        Ok(_) => Err(format!("connected to {OUTSIDE}")),
        // A timeout would mean that the packet left.
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            Err(format!("{OUTSIDE} timed out instead of being refused"))
        }
        Err(_) => Ok(()),
    }
}
