use std::fs::File;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const BUFFER_SIZE: usize = 16_384;
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const TCP_READ_TIMEOUT: Duration = Duration::from_secs(10);

pub fn start_server(port: i32) -> io::Result<TcpListener> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let enabled: libc::c_int = 1;
    for option in [libc::SO_REUSEADDR, libc::SO_REUSEPORT] {
        let result = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                (&enabled as *const libc::c_int).cast(),
                std::mem::size_of_val(&enabled) as libc::socklen_t,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(error);
        }
    }

    let address = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: (port as u16).to_be(),
        sin_addr: libc::in_addr { s_addr: 0 },
        sin_zero: [0; 8],
    };
    let bind_result = unsafe {
        libc::bind(
            fd,
            (&address as *const libc::sockaddr_in).cast(),
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    if bind_result < 0 {
        let error = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(error);
    }
    if unsafe { libc::listen(fd, 3) } < 0 {
        let error = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(error);
    }

    let socket = unsafe { TcpListener::from_raw_fd(fd) };
    crate::logging::info(format!("TCP server listening on {port}"));
    Ok(socket)
}

pub fn forward(stream: TcpStream, usb: File) -> io::Result<()> {
    stream.set_read_timeout(Some(TCP_READ_TIMEOUT))?;
    let usb_flags = unsafe { libc::fcntl(usb.as_raw_fd(), libc::F_GETFL) };
    if usb_flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(usb.as_raw_fd(), libc::F_SETFL, usb_flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    crate::logging::info("Forwarding data between TCP and USB");

    let tcp_read = stream.try_clone()?;
    let tcp_write = stream.try_clone()?;
    let usb_read = usb.try_clone()?;
    let usb_write = usb;
    let should_exit = Arc::new(AtomicBool::new(false));

    let tcp_to_usb_exit = Arc::clone(&should_exit);
    let tcp_to_usb = thread::Builder::new()
        .name("tcp-to-usb".to_owned())
        .spawn(move || {
            let result = forward_tcp_to_usb(
                tcp_read.as_raw_fd(),
                usb_write.as_raw_fd(),
                &tcp_to_usb_exit,
            );
            tcp_to_usb_exit.store(true, Ordering::SeqCst);
            result
        })?;

    let usb_to_tcp_exit = Arc::clone(&should_exit);
    let usb_to_tcp = match thread::Builder::new()
        .name("usb-to-tcp".to_owned())
        .spawn(move || {
            let result = forward_raw(
                usb_read.as_raw_fd(),
                tcp_write.as_raw_fd(),
                &usb_to_tcp_exit,
                None,
            );
            usb_to_tcp_exit.store(true, Ordering::SeqCst);
            result
        }) {
        Ok(thread) => thread,
        Err(error) => {
            should_exit.store(true, Ordering::SeqCst);
            let _ = tcp_to_usb.join();
            return Err(error);
        }
    };

    let tcp_result = tcp_to_usb
        .join()
        .map_err(|_| io::Error::other("TCP-to-USB forwarding thread panicked"));
    should_exit.store(true, Ordering::SeqCst);
    let usb_result = usb_to_tcp
        .join()
        .map_err(|_| io::Error::other("USB-to-TCP forwarding thread panicked"));

    crate::logging::info("Forwarding stopped");
    normalize_cancellation(tcp_result?)?;
    normalize_cancellation(usb_result?)
}

fn normalize_cancellation(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(()),
        result => result,
    }
}

fn forward_tcp_to_usb(tcp_fd: RawFd, usb_fd: RawFd, should_exit: &AtomicBool) -> io::Result<()> {
    let mut buffer = [0; BUFFER_SIZE];
    loop {
        let length = match read_frame(tcp_fd, &mut buffer, should_exit) {
            Ok(Some(length)) => length,
            Ok(None) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                if should_exit.load(Ordering::SeqCst) {
                    return Ok(());
                }
                continue;
            }
            Err(error) => {
                crate::logging::info(format!("Read from TCP failed: {error}"));
                return Err(error);
            }
        };

        write_all_fd(usb_fd, &buffer[..length], should_exit, false)?;
    }
}

fn forward_raw(
    read_fd: RawFd,
    write_fd: RawFd,
    should_exit: &AtomicBool,
    timeout: Option<Duration>,
) -> io::Result<()> {
    let mut buffer = [0; BUFFER_SIZE];
    loop {
        match read_some(read_fd, &mut buffer, should_exit, timeout)? {
            Some(length) => write_all_fd(write_fd, &buffer[..length], should_exit, true)?,
            None => return Ok(()),
        }
    }
}

fn read_frame(fd: RawFd, buffer: &mut [u8], should_exit: &AtomicBool) -> io::Result<Option<usize>> {
    let Some(()) = read_exact_fd(fd, &mut buffer[..4], should_exit, Some(TCP_READ_TIMEOUT))? else {
        return Ok(None);
    };

    let mut payload_length = usize::from(u16::from_be_bytes([buffer[2], buffer[3]]));
    if buffer[1] & 0x03 == 0x01 {
        payload_length += 4;
    }
    let frame_length = 4usize
        .checked_add(payload_length)
        .filter(|length| *length <= buffer.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "TCP frame exceeds buffer"))?;

    let Some(()) = read_exact_fd(
        fd,
        &mut buffer[4..frame_length],
        should_exit,
        Some(TCP_READ_TIMEOUT),
    )?
    else {
        return Ok(None);
    };

    Ok(Some(frame_length))
}

fn read_exact_fd(
    fd: RawFd,
    buffer: &mut [u8],
    should_exit: &AtomicBool,
    timeout: Option<Duration>,
) -> io::Result<Option<()>> {
    let deadline = timeout.map(|limit| Instant::now() + limit);
    let mut offset = 0;
    while offset < buffer.len() {
        if should_exit.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "forwarding stopped",
            ));
        }
        if !wait_for_fd(fd, libc::POLLIN, should_exit, deadline)? {
            return if offset == 0 {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed in the middle of a frame",
                ))
            };
        }

        let count = unsafe {
            libc::read(
                fd,
                buffer[offset..].as_mut_ptr().cast(),
                buffer.len() - offset,
            )
        };
        if count == 0 {
            return if offset == 0 {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed in the middle of a frame",
                ))
            };
        }
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted
                || error.kind() == io::ErrorKind::WouldBlock
            {
                continue;
            }
            return Err(error);
        }
        offset += count as usize;
    }
    Ok(Some(()))
}

fn read_some(
    fd: RawFd,
    buffer: &mut [u8],
    should_exit: &AtomicBool,
    timeout: Option<Duration>,
) -> io::Result<Option<usize>> {
    let deadline = timeout.map(|limit| Instant::now() + limit);
    loop {
        if should_exit.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if !wait_for_fd(fd, libc::POLLIN, should_exit, deadline)? {
            return Ok(None);
        }
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count == 0 {
            return Ok(None);
        }
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted
                || error.kind() == io::ErrorKind::WouldBlock
            {
                continue;
            }
            return Err(error);
        }
        return Ok(Some(count as usize));
    }
}

fn write_all_fd(
    fd: RawFd,
    mut buffer: &[u8],
    should_exit: &AtomicBool,
    is_socket: bool,
) -> io::Result<()> {
    while !buffer.is_empty() {
        if should_exit.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "forwarding stopped",
            ));
        }
        wait_for_fd(fd, libc::POLLOUT, should_exit, None)?;
        let count = unsafe {
            if is_socket {
                libc::send(
                    fd,
                    buffer.as_ptr().cast(),
                    buffer.len(),
                    libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
                )
            } else {
                libc::write(fd, buffer.as_ptr().cast(), buffer.len())
            }
        };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted
                || error.kind() == io::ErrorKind::WouldBlock
            {
                continue;
            }
            return Err(error);
        }
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "write returned zero",
            ));
        }
        buffer = &buffer[count as usize..];
    }
    Ok(())
}

fn wait_for_fd(
    fd: RawFd,
    events: libc::c_short,
    should_exit: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    loop {
        if should_exit.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "forwarding stopped",
            ));
        }
        let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "socket read timed out",
            ));
        }
        let timeout = remaining
            .map(|remaining| remaining.min(POLL_INTERVAL))
            .unwrap_or(POLL_INTERVAL);
        let mut descriptor = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let result = unsafe {
            libc::poll(
                &mut descriptor,
                1,
                timeout.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if result == 0 {
            continue;
        }
        if descriptor.revents & libc::POLLNVAL != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid file descriptor",
            ));
        }
        if descriptor.revents & (events | libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_binds_and_accepts_a_connection() {
        let listener = start_server(0).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        drop((client, accepted));
    }

    #[test]
    fn frame_length_includes_extra_header_for_first_fragment() {
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&[0, 1, 0, 3]);
        let exit = AtomicBool::new(false);
        assert_eq!(read_frame_from_slice(&bytes, &exit).unwrap(), 11);
    }

    #[test]
    fn frame_without_first_fragment_uses_four_byte_header() {
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&[0, 0, 0, 3]);
        let exit = AtomicBool::new(false);
        assert_eq!(read_frame_from_slice(&bytes, &exit).unwrap(), 7);
    }

    #[test]
    fn canceled_tcp_forwarding_thread_exits_cleanly() {
        let should_exit = AtomicBool::new(true);
        assert!(forward_tcp_to_usb(-1, -1, &should_exit).is_ok());
    }

    fn read_frame_from_slice(bytes: &[u8], should_exit: &AtomicBool) -> io::Result<usize> {
        let (reader, writer) = unsafe {
            let mut fds = [0; 2];
            assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
            (fds[0], fds[1])
        };
        let _ = unsafe { libc::write(writer, bytes.as_ptr().cast(), bytes.len()) };
        unsafe {
            libc::close(writer);
        }
        let mut buffer = [0; BUFFER_SIZE];
        let result = read_frame(reader, &mut buffer, should_exit)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "test input ended unexpectedly",
            )
        });
        unsafe {
            libc::close(reader);
        }
        result
    }
}
