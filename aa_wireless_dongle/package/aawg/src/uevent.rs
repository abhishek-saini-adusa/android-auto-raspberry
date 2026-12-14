use std::collections::HashMap;
use std::io;
use std::os::fd::RawFd;
use std::sync::mpsc::Sender;
use std::thread;

pub type Uevent = HashMap<String, String>;

pub fn start(sender: Sender<Uevent>) -> io::Result<thread::JoinHandle<()>> {
    let socket = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    address.nl_pid = unsafe { libc::getpid() as u32 };
    address.nl_groups = u32::MAX;
    let bind_result = unsafe {
        libc::bind(
            socket,
            (&address as *const libc::sockaddr_nl).cast(),
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    if bind_result < 0 {
        let error = io::Error::last_os_error();
        unsafe { libc::close(socket) };
        return Err(error);
    }

    let enabled: libc::c_int = 1;
    let option_result = unsafe {
        libc::setsockopt(
            socket,
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&enabled as *const libc::c_int).cast(),
            std::mem::size_of_val(&enabled) as libc::socklen_t,
        )
    };
    if option_result < 0 {
        let error = io::Error::last_os_error();
        unsafe { libc::close(socket) };
        return Err(error);
    }

    thread::Builder::new()
        .name("uevent-monitor".to_owned())
        .spawn(move || monitor_loop(socket, sender))
}

fn monitor_loop(socket: RawFd, sender: Sender<Uevent>) {
    let mut buffer = [0u8; 8192];
    loop {
        let length = unsafe { libc::read(socket, buffer.as_mut_ptr().cast(), buffer.len()) };
        if length < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            crate::logging::info(format!("Read from netlink socket failed: {error}"));
            continue;
        }
        if length == 0 {
            continue;
        }

        let mut env = Uevent::new();
        for item in buffer[..length as usize].split(|byte| *byte == 0) {
            if let Some(separator) = item.iter().position(|byte| *byte == b'=') {
                if separator > 0 {
                    let name = String::from_utf8_lossy(&item[..separator]).into_owned();
                    let value = String::from_utf8_lossy(&item[separator + 1..]).into_owned();
                    env.entry(name).or_insert(value);
                }
            }
        }
        if env.get("DEVNAME").map(String::as_str) != Some("usb_accessory")
            || env.get("ACCESSORY").map(String::as_str) != Some("START")
        {
            continue;
        }
        if sender.send(env).is_err() {
            break;
        }
    }

    unsafe { libc::close(socket) };
}
