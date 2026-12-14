mod bluetooth;
mod config;
mod logging;
mod protocol;
mod proxy;
mod uevent;
mod usb;

use std::fs::OpenOptions;
use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use bluetooth::BluetoothController;
use config::{Config, ConnectionStrategy};
use usb::UsbManager;

fn main() {
    logging::init();
    if let Err(error) = run() {
        logging::info(format!("AA Wireless Dongle failed: {error}"));
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    logging::info("AA Wireless Dongle");
    let config = Config::from_environment();

    let (uevent_sender, uevent_receiver) = mpsc::channel();
    let _uevent_thread = uevent::start(uevent_sender)?;
    let usb = UsbManager::new(uevent_receiver);
    let bluetooth = BluetoothController::start(config.clone())?;

    if config.connection_strategy == ConnectionStrategy::DongleMode {
        bluetooth.power_on();
    }

    loop {
        if config.connection_strategy == ConnectionStrategy::UsbFirst {
            logging::info("Waiting for the accessory to connect first");
            usb.enable_default_and_wait_for_accessory(None)?;
        }

        logging::info("Starting TCP server");
        let listener = proxy::start_server(config.wifi.port)?;
        if config.connection_strategy != ConnectionStrategy::DongleMode {
            bluetooth.power_on();
        }
        bluetooth.start_connect_retry();

        logging::info("Waiting for a TCP connection");
        let (stream, address) = listener.accept()?;
        logging::info(format!("TCP server accepted connection from {address}"));
        bluetooth.stop_connect_retry();

        if config.connection_strategy != ConnectionStrategy::UsbFirst
            && !usb.enable_default_and_wait_for_accessory(Some(Duration::from_secs(30)))?
        {
            usb.disable_gadget();
            if config.connection_strategy != ConnectionStrategy::DongleMode {
                thread::sleep(Duration::from_secs(2));
            }
            continue;
        }

        match OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/usb_accessory")
        {
            Ok(device) => {
                logging::info("Opened USB accessory");
                if let Err(error) = proxy::forward(stream, device) {
                    logging::info(format!("USB/TCP forwarding stopped with an error: {error}"));
                }
            }
            Err(error) => {
                logging::info(format!("Could not open /dev/usb_accessory: {error}"));
            }
        }

        usb.disable_gadget();
        if config.connection_strategy != ConnectionStrategy::DongleMode {
            thread::sleep(Duration::from_secs(2));
        }
    }
}
