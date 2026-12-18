//! Esperas sobre sockets (lo que en Unix es `poll`).

use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::time::Duration;
use windows::Win32::Networking::WinSock::{POLLERR, POLLHUP, POLLRDNORM, SOCKET, WSAPOLLFD, WSAPoll};

/// Dos sockets conectados entre sí por la interfaz local (como `socketpair`),
/// ya en modo no bloqueante: sirven para despertar un hilo que espera en
/// [`readable`] desde otro.
pub fn socket_pair() -> std::io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let a = TcpStream::connect(listener.local_addr()?)?;
    let (b, _) = listener.accept()?;
    a.set_nodelay(true)?;
    for s in [&a, &b] {
        s.set_nonblocking(true)?;
    }
    Ok((a, b))
}

/// Espera (como mucho `timeout`) a que alguno de `sockets` tenga datos, se
/// cierre o falle. Devuelve, para cada uno, si está listo para leer.
pub fn readable<const N: usize>(sockets: [&dyn AsRawSocket; N], timeout: Duration) -> [bool; N] {
    let mut fds = sockets.map(|s| WSAPOLLFD { fd: SOCKET(s.as_raw_socket() as usize), events: POLLRDNORM, revents: Default::default() });
    // Se redondea hacia arriba al milisegundo: nunca antes de tiempo.
    let millis = (timeout.as_millis().min(i32::MAX as u128 - 1) + 1) as i32;
    // SAFETY: `fds` es un array local de `N` entradas con sockets vivos (los
    // retienen las referencias de quien llama durante toda la llamada).
    let ready = unsafe { WSAPoll(fds.as_mut_ptr(), N as u32, millis) };
    if ready <= 0 {
        return [false; N];
    }
    fds.map(|fd| (fd.revents.0 & (POLLRDNORM.0 | POLLHUP.0 | POLLERR.0)) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn wakes_on_data_and_times_out_without_it() {
        let (mut a, b) = socket_pair().unwrap();
        let start = std::time::Instant::now();
        assert_eq!(readable([&b], Duration::from_millis(50)), [false]);
        assert!(start.elapsed() >= Duration::from_millis(40));
        a.write_all(&[1]).unwrap();
        assert_eq!(readable([&b, &a], Duration::from_secs(5)), [true, false]);
    }
}
