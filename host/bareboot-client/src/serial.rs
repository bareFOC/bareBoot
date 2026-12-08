#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use crate::error::HostError;
#[cfg(target_os = "linux")]
use crate::transport::HostBus;

#[cfg(target_os = "linux")]
pub struct SerialBus {
    file: std::fs::File,
}

#[cfg(target_os = "linux")]
impl SerialBus {
    pub fn write_raw(&mut self, data: &[u8]) -> Result<(), HostError> {
        use std::io::Write;
        self.file.write_all(data).map_err(|e| HostError(e.to_string()))?;
        self.file.flush().map_err(|e| HostError(e.to_string()))?;
        Ok(())
    }

    pub fn touch_1200_baud(device: &str) -> Result<(), HostError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(device)
            .map_err(|e| HostError(format!("failed to open {device}: {e}")))?;
        let fd = file.as_raw_fd();
        unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut termios) == 0 {
                libc::cfsetispeed(&mut termios, libc::B1200);
                libc::cfsetospeed(&mut termios, libc::B1200);
                libc::tcsetattr(fd, libc::TCSANOW, &termios);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
        drop(file);
        Ok(())
    }

    pub fn request_serial_bootloader(device: &str, baud: u32) -> Result<(), HostError> {
        let mut bus = Self::new(device, baud)?;
        bus.write_raw(bareboot_protocol::SERIAL_BL_REQ)?;
        std::thread::sleep(Duration::from_millis(100));
        Ok(())
    }

    pub fn new(device: &str, baud: u32) -> Result<Self, HostError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(device)
            .map_err(|e| HostError(format!("failed to open {device}: {e}")))?;

        let fd = file.as_raw_fd();
        unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut termios) != 0 {
                return Err(HostError("tcgetattr failed".to_string()));
            }
            libc::cfmakeraw(&mut termios);

            let speed = termios_baud(baud).unwrap_or(libc::B115200);
            libc::cfsetispeed(&mut termios, speed);
            libc::cfsetospeed(&mut termios, speed);

            // Return after one decisecond when no bytes are available.
            termios.c_cc[libc::VMIN as usize] = 0;
            termios.c_cc[libc::VTIME as usize] = 1;

            if libc::tcsetattr(fd, libc::TCSANOW, &termios) != 0 {
                return Err(HostError("tcsetattr failed".to_string()));
            }
        }

        unsafe { libc::tcflush(file.as_raw_fd(), libc::TCIFLUSH); }
        Ok(Self { file })
    }
}

#[cfg(target_os = "linux")]
impl HostBus for SerialBus {
    fn exchange(&mut self, frame: &[u8], timeout: Duration) -> Result<Vec<u8>, HostError> {
        use std::io::{Read, Write};

        for &byte in frame {
            let one = [byte];
            self.file
                .write_all(&one)
                .map_err(|e| HostError(format!("serial write failed: {e}")))?;
            self.file
                .flush()
                .map_err(|e| HostError(format!("serial flush failed: {e}")))?;
            std::thread::sleep(std::time::Duration::from_micros(5000));
        }

        let start = std::time::Instant::now();
        let mut rx_buf = Vec::new();
        while start.elapsed() < timeout {
            let mut tmp = [0u8; 256];
            match self.file.read(&mut tmp) {
                Ok(0) => {
                    if rx_buf.is_empty() {
                        continue;
                    }
                    break;
                }
                Ok(n) => {

                    rx_buf.extend_from_slice(&tmp[..n]);
                    let scanres = bareboot_protocol::scan(&rx_buf);

                    match scanres {
                        bareboot_protocol::FrameParse::Complete { frame_len, .. } => {
                            return Ok(rx_buf[..frame_len].to_vec());
                        }
                        bareboot_protocol::FrameParse::Invalid { drop } => {
                            if drop > 0 && drop <= rx_buf.len() {
                                rx_buf.drain(..drop);
                            } else {
                                rx_buf.clear();
                            }
                        }
                        bareboot_protocol::FrameParse::NeedMore => {}
                    }
                }
                Err(_e) => {
                    if !rx_buf.is_empty() {
                        break;
                    }
                }
            }
        }
        Err(HostError("serial response timeout".to_string()))
    }
}

#[cfg(target_os = "linux")]
fn termios_baud(baud: u32) -> Option<libc::speed_t> {
    // Standard rates incl. the UART Multibus operating tiers (115200 boot,
    // 1 Mbps default, 2 Mbps opt-in) via Linux B-other constants.
    Some(match baud {
        9600 => libc::B9600,
        19200 => libc::B19200,
        38400 => libc::B38400,
        57600 => libc::B57600,
        115200 => libc::B115200,
        230400 => libc::B230400,
        460800 => libc::B460800,
        500000 => libc::B500000,
        576000 => libc::B576000,
        921600 => libc::B921600,
        1000000 => libc::B1000000,
        1152000 => libc::B1152000,
        1500000 => libc::B1500000,
        2000000 => libc::B2000000,
        _ => return None,
    })
}

#[cfg(target_os = "linux")]
impl SerialBus {
    /// Switch the baud rate in place (UART Multibus SET_BAUD host side:
    /// after the commit delay, with the new tier already live on nodes).
    pub fn set_baud(&mut self, baud: u32) -> Result<(), HostError> {
        use std::os::unix::io::AsRawFd;
        let speed = termios_baud(baud)
            .ok_or_else(|| HostError(format!("unsupported serial baud: {baud}")))?;
        let fd = self.file.as_raw_fd();
        unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut termios) != 0 {
                return Err(HostError("tcgetattr failed in set_baud".to_string()));
            }
            libc::cfsetispeed(&mut termios, speed);
            libc::cfsetospeed(&mut termios, speed);
            if libc::tcsetattr(fd, libc::TCSANOW, &termios) != 0 {
                return Err(HostError("tcsetattr failed in set_baud".to_string()));
            }
            libc::tcflush(fd, libc::TCIFLUSH);
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl crate::multibus::MultibusByteIo for SerialBus {
    fn write_all(&mut self, data: &[u8]) -> Result<(), HostError> {
        use std::io::Write;
        self.file
            .write_all(data)
            .map_err(|e| HostError(format!("serial multibus write failed: {e}")))?;
        self.file
            .flush()
            .map_err(|e| HostError(format!("serial multibus flush failed: {e}")))
    }

    fn read_available(&mut self, buf: &mut [u8]) -> Result<usize, HostError> {
        use std::io::Read;
        self.file
            .read(buf)
            .map_err(|e| HostError(format!("serial multibus read failed: {e}")))
    }

    fn set_baud(&mut self, baud: u32) -> Result<(), HostError> {
        SerialBus::set_baud(self, baud)
    }
}
