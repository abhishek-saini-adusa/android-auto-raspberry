use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dbus::arg::{OwnedFd, PropMap, RefArg, Variant};
use dbus::ffidisp::Connection;
use dbus::{Message, Path};
use dbus_tree::{Access, Factory, MTFn, MethodErr, Tree};

use crate::config::{Config, ConnectionStrategy};
use crate::logging;
use crate::protocol::{self, MessageId};

const BLUEZ_BUS_NAME: &str = "org.bluez";
const ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
const DEVICE_INTERFACE: &str = "org.bluez.Device1";
const PROFILE_MANAGER_INTERFACE: &str = "org.bluez.ProfileManager1";
const ADVERTISING_MANAGER_INTERFACE: &str = "org.bluez.LEAdvertisingManager1";
const PROFILE_INTERFACE: &str = "org.bluez.Profile1";
const ADVERTISEMENT_INTERFACE: &str = "org.bluez.LEAdvertisement1";
const ADAPTER_ALIAS_PREFIX: &str = "WirelessAADongle-";
const ADAPTER_ALIAS_DONGLE_PREFIX: &str = "AndroidAuto-Dongle-";
const AAWG_PROFILE_PATH: &str = "/com/aawgd/bluetooth/aawg";
const AAWG_PROFILE_UUID: &str = "4de17a00-52cb-11e6-bdf4-0800200c9a66";
const HSP_PROFILE_PATH: &str = "/com/aawgd/bluetooth/hsp";
const HSP_AG_UUID: &str = "00001112-0000-1000-8000-00805f9b34fb";
const HSP_HS_UUID: &str = "00001108-0000-1000-8000-00805f9b34fb";
const ADVERTISEMENT_PATH: &str = "/com/aawgd/bluetooth/advertisement";

enum Command {
    PowerOn,
    StartRetry,
    StopRetry,
    Shutdown,
}

pub struct BluetoothController {
    sender: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl BluetoothController {
    pub fn start(config: Config) -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let (ready_sender, ready_receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("bluetooth".to_owned())
            .spawn(move || {
                if let Err(error) = run(config, receiver, ready_sender.clone()) {
                    let _ = ready_sender.send(Err(error.to_string()));
                    logging::info(format!("Bluetooth service stopped: {error}"));
                }
            })?;

        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                sender,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(io::Error::other(error))
            }
            Err(error) => {
                let _ = thread.join();
                Err(io::Error::other(format!(
                    "Bluetooth service failed to start: {error}"
                )))
            }
        }
    }

    pub fn power_on(&self) {
        self.send(Command::PowerOn);
    }

    pub fn start_connect_retry(&self) {
        self.send(Command::StartRetry);
    }

    pub fn stop_connect_retry(&self) {
        self.send(Command::StopRetry);
    }

    fn send(&self, command: Command) {
        if let Err(error) = self.sender.send(command) {
            logging::info(format!("Could not send Bluetooth command: {error}"));
        }
    }
}

impl Drop for BluetoothController {
    fn drop(&mut self) {
        let _ = self.sender.send(Command::Shutdown);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                logging::info("Bluetooth service thread panicked");
            }
        }
    }
}

fn run(
    config: Config,
    receiver: Receiver<Command>,
    ready_sender: Sender<Result<(), String>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let connection = Connection::new_system()?;
    let alias_prefix = if config.connection_strategy == ConnectionStrategy::DongleMode {
        ADAPTER_ALIAS_DONGLE_PREFIX
    } else {
        ADAPTER_ALIAS_PREFIX
    };
    let adapter_alias = format!("{alias_prefix}{}", config.unique_suffix);
    let adapter_path = find_adapter(&connection)?;
    if let Some(path) = adapter_path.as_deref() {
        logging::info(format!("Using bluetooth adapter at path: {path}"));
        set_property(
            &connection,
            path,
            ADAPTER_INTERFACE,
            "Alias",
            adapter_alias.clone(),
        )?;
        logging::info(format!("Bluetooth adapter alias: {adapter_alias}"));
    } else {
        logging::info("Did not find any bluetooth adapters");
    }

    let tree = build_profile_tree(config.clone());
    tree.set_registered(&connection, true)?;
    register_profiles(&connection, &config)?;
    connection.add_handler(tree);
    let _ = ready_sender.send(Ok(()));

    let mut retry_enabled = false;
    let mut next_retry = Instant::now();
    loop {
        connection.incoming(100).next();

        while let Ok(command) = receiver.try_recv() {
            match command {
                Command::PowerOn => {
                    if let Some(path) = adapter_path.as_deref() {
                        set_power(&connection, path, true)?;
                        set_pairable(&connection, path, true)?;
                        if config.connection_strategy == ConnectionStrategy::DongleMode {
                            start_advertising(&connection, path, &adapter_alias)?;
                        }
                    }
                }
                Command::StartRetry => {
                    retry_enabled = adapter_path.is_some();
                    next_retry = Instant::now();
                }
                Command::StopRetry => {
                    retry_enabled = false;
                    if config.connection_strategy != ConnectionStrategy::DongleMode {
                        power_off(&connection, adapter_path.as_deref(), &config)?;
                    }
                }
                Command::Shutdown => {
                    power_off(&connection, adapter_path.as_deref(), &config)?;
                    return Ok(());
                }
            }
        }

        if retry_enabled && Instant::now() >= next_retry {
            connect_device(&connection, &config);
            next_retry = Instant::now() + Duration::from_secs(20);
        }
    }
}

fn find_adapter(connection: &Connection) -> Result<Option<String>, dbus::Error> {
    let objects = get_managed_objects(connection)?;
    for (path, interfaces) in objects {
        if interfaces.contains_key(ADAPTER_INTERFACE) {
            return Ok(Some(path.to_string()));
        }
    }
    Ok(None)
}

fn get_managed_objects(
    connection: &Connection,
) -> Result<HashMap<Path<'static>, HashMap<String, PropMap>>, dbus::Error> {
    let message = new_method_call(
        BLUEZ_BUS_NAME,
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
    )?;
    Ok(connection
        .send_with_reply_and_block(message, 5000)?
        .read1()?)
}

fn register_profiles(connection: &Connection, config: &Config) -> Result<(), dbus::Error> {
    let mut aawg_properties = PropMap::new();
    insert_property(&mut aawg_properties, "Name", "AA Wireless".to_owned());
    insert_property(&mut aawg_properties, "Role", "server".to_owned());
    insert_property(&mut aawg_properties, "Channel", 8u16);
    register_profile(
        connection,
        AAWG_PROFILE_PATH,
        AAWG_PROFILE_UUID,
        aawg_properties,
    )?;
    logging::info("Bluetooth AA Wireless profile active");

    if config.connection_strategy != ConnectionStrategy::DongleMode {
        let mut hsp_properties = PropMap::new();
        insert_property(&mut hsp_properties, "Name", "HSP HS".to_owned());
        register_profile(connection, HSP_PROFILE_PATH, HSP_HS_UUID, hsp_properties)?;
        logging::info("HSP Handset profile active");
    }
    Ok(())
}

fn register_profile(
    connection: &Connection,
    path: &str,
    uuid: &str,
    properties: PropMap,
) -> Result<(), dbus::Error> {
    let object_path =
        Path::new(path).map_err(|_| dbus::Error::new_failed("invalid profile path"))?;
    let message = new_method_call(
        BLUEZ_BUS_NAME,
        "/org/bluez",
        PROFILE_MANAGER_INTERFACE,
        "RegisterProfile",
    )?
    .append3(object_path, uuid, properties);
    connection.send_with_reply_and_block(message, 5000)?;
    Ok(())
}

fn build_profile_tree(config: Config) -> Tree<MTFn<()>, ()> {
    let factory = Factory::new_fn::<()>();
    let wifi = config.wifi.clone();
    let aawg = factory
        .interface(PROFILE_INTERFACE, ())
        .add_m(factory.method("Release", (), |method| {
            logging::info("AA Wireless Release");
            Ok(vec![method.msg.method_return()])
        }))
        .add_m(
            factory
                .method("NewConnection", (), move |method| {
                    let (path, fd, _properties): (Path<'static>, OwnedFd, PropMap) =
                        method.msg.read3()?;
                    logging::info(format!("AA Wireless NewConnection, path: {path}"));
                    if let Err(error) = launch_android_auto(fd, &wifi) {
                        logging::info(format!("Bluetooth launch sequence failed: {error}"));
                        return Err(MethodErr::failed(&error.to_string()));
                    }
                    logging::info("Bluetooth launch sequence completed");
                    Ok(vec![method.msg.method_return()])
                })
                .inarg::<Path<'static>, _>("device")
                .inarg::<OwnedFd, _>("fd")
                .inarg::<PropMap, _>("properties"),
        )
        .add_m(
            factory
                .method("RequestDisconnection", (), |method| {
                    let _path: Path<'static> = method.msg.read1()?;
                    logging::info("AA Wireless RequestDisconnection");
                    Ok(vec![method.msg.method_return()])
                })
                .inarg::<Path<'static>, _>("device"),
        );

    let hsp = factory
        .interface(PROFILE_INTERFACE, ())
        .add_m(factory.method("Release", (), |method| {
            logging::info("HSP HS Release");
            Ok(vec![method.msg.method_return()])
        }))
        .add_m(
            factory
                .method("NewConnection", (), |method| {
                    let (_path, _fd, _properties): (Path<'static>, OwnedFd, PropMap) =
                        method.msg.read3()?;
                    logging::info("HSP HS NewConnection");
                    Ok(vec![method.msg.method_return()])
                })
                .inarg::<Path<'static>, _>("device")
                .inarg::<OwnedFd, _>("fd")
                .inarg::<PropMap, _>("properties"),
        )
        .add_m(
            factory
                .method("RequestDisconnection", (), |method| {
                    let _path: Path<'static> = method.msg.read1()?;
                    logging::info("HSP HS RequestDisconnection");
                    Ok(vec![method.msg.method_return()])
                })
                .inarg::<Path<'static>, _>("device"),
        );

    let mut tree = factory.tree(()).add(
        factory
            .object_path(AAWG_PROFILE_PATH, ())
            .introspectable()
            .add(aawg),
    );
    if config.connection_strategy != ConnectionStrategy::DongleMode {
        tree = tree.add(
            factory
                .object_path(HSP_PROFILE_PATH, ())
                .introspectable()
                .add(hsp),
        );
    }

    let advertisement = factory
        .interface(ADVERTISEMENT_INTERFACE, ())
        .add_m(factory.method("Release", (), |method| {
            logging::info("Bluetooth LE Advertisement released");
            Ok(vec![method.msg.method_return()])
        }))
        .add_p(
            factory
                .property::<String, _>("Type", ())
                .access(Access::Read)
                .emits_changed(dbus_tree::EmitsChangedSignal::Const)
                .on_get(|iter, _| {
                    iter.append("peripheral");
                    Ok(())
                }),
        )
        .add_p(
            factory
                .property::<Vec<String>, _>("ServiceUUIDs", ())
                .access(Access::Read)
                .emits_changed(dbus_tree::EmitsChangedSignal::Const)
                .on_get(|iter, _| {
                    iter.append(vec![AAWG_PROFILE_UUID.to_owned()]);
                    Ok(())
                }),
        )
        .add_p(
            factory
                .property::<String, _>("LocalName", ())
                .access(Access::Read)
                .emits_changed(dbus_tree::EmitsChangedSignal::Const)
                .on_get(move |iter, _| {
                    iter.append(adapter_alias_for_advertisement(&config));
                    Ok(())
                }),
        );

    tree.add(
        factory
            .object_path(ADVERTISEMENT_PATH, ())
            .introspectable()
            .add(advertisement),
    )
    .add(factory.object_path("/", ()).introspectable())
}

fn adapter_alias_for_advertisement(config: &Config) -> String {
    let prefix = if config.connection_strategy == ConnectionStrategy::DongleMode {
        ADAPTER_ALIAS_DONGLE_PREFIX
    } else {
        ADAPTER_ALIAS_PREFIX
    };
    format!("{prefix}{}", config.unique_suffix)
}

fn launch_android_auto(fd: OwnedFd, wifi: &crate::config::WifiInfo) -> io::Result<()> {
    let fd = fd.into_fd();
    let mut stream = unsafe { File::from_raw_fd(fd) };
    let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }

    logging::info(format!(
        "Sending WifiStartRequest (ip: {}, port: {})",
        wifi.ip_address, wifi.port
    ));
    protocol::send_wifi_start_request(&mut stream, wifi)?;

    let message_id = protocol::read_message(&mut stream)?;
    if message_id != MessageId::WifiInfoRequest {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected WifiInfoRequest, got {message_id:?}"),
        ));
    }

    logging::info(format!(
        "Sending WifiInfoResponse (ssid: {}, bssid: {})",
        wifi.ssid, wifi.bssid
    ));
    protocol::send_wifi_info_response(&mut stream, wifi)?;
    protocol::read_message(&mut stream)?;
    protocol::read_message(&mut stream)?;
    Ok(())
}

fn set_property<T: RefArg + 'static>(
    connection: &Connection,
    path: &str,
    interface: &str,
    property: &str,
    value: T,
) -> Result<(), dbus::Error> {
    let message = new_method_call(
        BLUEZ_BUS_NAME,
        path,
        "org.freedesktop.DBus.Properties",
        "Set",
    )?
    .append3(
        interface,
        property,
        Variant(Box::new(value) as Box<dyn RefArg>),
    );
    connection.send_with_reply_and_block(message, 5000)?;
    Ok(())
}

fn set_power(connection: &Connection, path: &str, on: bool) -> Result<(), dbus::Error> {
    set_property(connection, path, ADAPTER_INTERFACE, "Powered", on)?;
    logging::info(format!(
        "Bluetooth adapter was powered {}",
        if on { "on" } else { "off" }
    ));
    Ok(())
}

fn set_pairable(connection: &Connection, path: &str, pairable: bool) -> Result<(), dbus::Error> {
    set_property(
        connection,
        path,
        ADAPTER_INTERFACE,
        "Discoverable",
        pairable,
    )?;
    set_property(connection, path, ADAPTER_INTERFACE, "Pairable", pairable)?;
    logging::info("Bluetooth adapter is now discoverable and pairable");
    Ok(())
}

fn start_advertising(
    connection: &Connection,
    adapter_path: &str,
    adapter_alias: &str,
) -> Result<(), dbus::Error> {
    let object_path = Path::new(ADVERTISEMENT_PATH)
        .map_err(|_| dbus::Error::new_failed("invalid advertisement path"))?;
    let message = new_method_call(
        BLUEZ_BUS_NAME,
        adapter_path,
        ADVERTISING_MANAGER_INTERFACE,
        "RegisterAdvertisement",
    )?
    .append2(object_path, PropMap::new());
    connection.send_with_reply_and_block(message, 5000)?;
    logging::info(format!("BLE Advertisement started ({adapter_alias})"));
    Ok(())
}

fn stop_advertising(connection: &Connection, adapter_path: &str) -> Result<(), dbus::Error> {
    let object_path = Path::new(ADVERTISEMENT_PATH)
        .map_err(|_| dbus::Error::new_failed("invalid advertisement path"))?;
    let message = new_method_call(
        BLUEZ_BUS_NAME,
        adapter_path,
        ADVERTISING_MANAGER_INTERFACE,
        "UnregisterAdvertisement",
    )?
    .append1(object_path);
    connection.send_with_reply_and_block(message, 5000)?;
    logging::info("BLE Advertisement stopped");
    Ok(())
}

fn power_off(
    connection: &Connection,
    adapter_path: Option<&str>,
    config: &Config,
) -> Result<(), dbus::Error> {
    let Some(path) = adapter_path else {
        return Ok(());
    };
    if config.connection_strategy == ConnectionStrategy::DongleMode {
        stop_advertising(connection, path)?;
    }
    set_power(connection, path, false)
}

fn connect_device(connection: &Connection, config: &Config) {
    let objects = match get_managed_objects(connection) {
        Ok(objects) => objects,
        Err(error) => {
            logging::info(format!("Could not list Bluetooth devices: {error}"));
            return;
        }
    };

    let device_paths: Vec<String> = objects
        .into_iter()
        .filter_map(|(path, interfaces)| {
            interfaces
                .contains_key(DEVICE_INTERFACE)
                .then(|| path.to_string())
        })
        .collect();
    if device_paths.is_empty() {
        logging::info("Did not find any connected bluetooth device");
        return;
    }

    let dongle_mode = config.connection_strategy == ConnectionStrategy::DongleMode;
    logging::info(format!("Found {} bluetooth devices", device_paths.len()));
    for path in device_paths {
        logging::info(format!(
            "Trying to connect bluetooth device at path: {path}"
        ));
        let connected = match get_property::<bool>(connection, &path, DEVICE_INTERFACE, "Connected")
        {
            Ok(connected) => connected,
            Err(error) => {
                logging::info(format!(
                    "Could not read connection state for device {path}: {error}"
                ));
                false
            }
        };
        if connected {
            if let Err(error) = call_empty_method(connection, &path, DEVICE_INTERFACE, "Disconnect")
            {
                logging::info(format!(
                    "Failed to disconnect device at path {path}: {error}"
                ));
            }
        }

        let uuid = if dongle_mode { "" } else { HSP_AG_UUID };
        match call_string_method(connection, &path, DEVICE_INTERFACE, "ConnectProfile", uuid) {
            Ok(()) => {
                logging::info("Bluetooth connected to the device");
                if !dongle_mode {
                    return;
                }
            }
            Err(error) if !dongle_mode => {
                logging::info(format!("Failed to connect device at path {path}: {error}"));
            }
            Err(_) => {}
        }
    }
    if !dongle_mode {
        logging::info("Failed to connect to any known bluetooth device");
    }
}

fn get_property<T: for<'a> dbus::arg::Get<'a>>(
    connection: &Connection,
    path: &str,
    interface: &str,
    property: &str,
) -> Result<T, dbus::Error> {
    let message = new_method_call(
        BLUEZ_BUS_NAME,
        path,
        "org.freedesktop.DBus.Properties",
        "Get",
    )?
    .append2(interface, property);
    Ok(connection
        .send_with_reply_and_block(message, 5000)?
        .read1::<Variant<T>>()
        .map(|variant| variant.0)?)
}

fn call_empty_method(
    connection: &Connection,
    path: &str,
    interface: &str,
    method: &str,
) -> Result<(), dbus::Error> {
    let message = new_method_call(BLUEZ_BUS_NAME, path, interface, method)?;
    connection.send_with_reply_and_block(message, 5000)?;
    Ok(())
}

fn call_string_method(
    connection: &Connection,
    path: &str,
    interface: &str,
    method: &str,
    value: &str,
) -> Result<(), dbus::Error> {
    let message = new_method_call(BLUEZ_BUS_NAME, path, interface, method)?.append1(value);
    connection.send_with_reply_and_block(message, 5000)?;
    Ok(())
}

fn insert_property<T: RefArg + 'static>(properties: &mut PropMap, key: &str, value: T) {
    properties.insert(key.to_owned(), Variant(Box::new(value) as Box<dyn RefArg>));
}

fn new_method_call(
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
) -> Result<Message, dbus::Error> {
    Message::new_method_call(destination, path, interface, method)
        .map_err(|error| dbus::Error::new_failed(&error))
}
