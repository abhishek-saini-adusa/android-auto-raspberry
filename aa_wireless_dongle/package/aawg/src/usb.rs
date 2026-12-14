use std::fs;
use std::io;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::Duration;

use crate::uevent::Uevent;

const DEFAULT_GADGET: &str = "default";
const ACCESSORY_GADGET: &str = "accessory";

pub struct UsbManager {
    udc_name: Option<String>,
    events: Receiver<Uevent>,
}

impl UsbManager {
    pub fn new(events: Receiver<Uevent>) -> Self {
        let udc_name = match fs::read_dir("/sys/class/udc") {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .find(|name| !name.starts_with('.')),
            Err(error) => {
                crate::logging::info(format!(
                    "USB Manager: Error opening /sys/class/udc/: {error}"
                ));
                None
            }
        };

        match &udc_name {
            Some(name) => crate::logging::info(format!("USB Manager: Found UDC {name}")),
            None => crate::logging::info("USB Manager: Did not find a valid UDC to use"),
        }

        let manager = Self { udc_name, events };
        manager.disable_gadget();
        manager
    }

    pub fn enable_default_and_wait_for_accessory(
        &self,
        timeout: Option<Duration>,
    ) -> io::Result<bool> {
        self.enable_gadget(DEFAULT_GADGET)?;
        crate::logging::info("USB Manager: Enabled default gadget");

        let start = std::time::Instant::now();
        loop {
            let event = match timeout {
                Some(limit) => {
                    let remaining = limit.saturating_sub(start.elapsed());
                    if remaining.is_zero() {
                        crate::logging::info(
                            "USB Manager: Timeout waiting for accessory start request",
                        );
                        return Ok(false);
                    }
                    match self.events.recv_timeout(remaining) {
                        Ok(event) => event,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            crate::logging::info(
                                "USB Manager: Timeout waiting for accessory start request",
                            );
                            return Ok(false);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(io::Error::new(
                                io::ErrorKind::BrokenPipe,
                                "uevent monitor stopped",
                            ));
                        }
                    }
                }
                None => self.events.recv().map_err(|_| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "uevent monitor stopped")
                })?,
            };

            if event.get("DEVNAME").map(String::as_str) != Some("usb_accessory")
                || event.get("ACCESSORY").map(String::as_str) != Some("START")
            {
                continue;
            }

            crate::logging::info("USB Manager: Received accessory start request");
            self.switch_to_accessory_gadget()?;
            return Ok(true);
        }
    }

    pub fn disable_gadget(&self) {
        for gadget in [DEFAULT_GADGET, ACCESSORY_GADGET] {
            if let Err(error) = self.write_gadget_file(gadget, "UDC", "") {
                crate::logging::info(format!(
                    "USB Manager: Could not disable {gadget} gadget: {error}"
                ));
            }
        }
        crate::logging::info("USB Manager: Disabled all USB gadgets");
    }

    fn switch_to_accessory_gadget(&self) -> io::Result<()> {
        self.write_gadget_file(DEFAULT_GADGET, "UDC", "")?;
        thread::sleep(Duration::from_millis(100));
        self.enable_gadget(ACCESSORY_GADGET)?;
        crate::logging::info("USB Manager: Switched to accessory gadget from default");
        Ok(())
    }

    fn enable_gadget(&self, gadget: &str) -> io::Result<()> {
        let udc = self.udc_name.as_deref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no USB device controller found")
        })?;
        self.write_gadget_file(gadget, "UDC", udc)
    }

    fn write_gadget_file(&self, gadget: &str, relative_path: &str, value: &str) -> io::Result<()> {
        let path = Path::new("/sys/kernel/config/usb_gadget")
            .join(gadget)
            .join(relative_path);
        fs::write(path, format!("{value}\n"))
    }
}
