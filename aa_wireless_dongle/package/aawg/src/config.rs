use std::fs;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionStrategy {
    DongleMode,
    PhoneFirst,
    UsbFirst,
}

#[derive(Clone, Debug)]
pub struct WifiInfo {
    pub ssid: String,
    pub key: String,
    pub bssid: String,
    pub ip_address: String,
    pub port: i32,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub connection_strategy: ConnectionStrategy,
    pub wifi: WifiInfo,
    pub unique_suffix: String,
}

impl Config {
    pub fn from_environment() -> Self {
        let connection_strategy = match env_i32("AAWG_CONNECTION_STRATEGY", 1) {
            0 => ConnectionStrategy::DongleMode,
            2 => ConnectionStrategy::UsbFirst,
            _ => ConnectionStrategy::PhoneFirst,
        };

        let unique_suffix = env_string("AAWG_UNIQUE_NAME_SUFFIX", String::new());
        let unique_suffix = if unique_suffix.is_empty() {
            let serial = fs::read("/sys/firmware/devicetree/base/serial-number")
                .map(|bytes| {
                    String::from_utf8_lossy(&bytes)
                        .trim_end_matches('\0')
                        .to_owned()
                })
                .unwrap_or_default();
            let serial = format!("00000000{serial}");
            serial[serial.len().saturating_sub(6)..].to_owned()
        } else {
            unique_suffix
        };

        let bssid = env_string(
            "AAWG_WIFI_BSSID",
            fs::read_to_string("/sys/class/net/wlan0/address")
                .unwrap_or_default()
                .trim()
                .to_owned(),
        );

        Self {
            connection_strategy,
            wifi: WifiInfo {
                ssid: env_string("AAWG_WIFI_SSID", "AAWirelessDongle".to_owned()),
                key: env_string("AAWG_WIFI_PASSWORD", "ConnectAAWirelessDongle".to_owned()),
                bssid,
                ip_address: env_string("AAWG_PROXY_IP_ADDRESS", "10.0.0.1".to_owned()),
                port: env_i32("AAWG_PROXY_PORT", 5288),
            },
            unique_suffix,
        }
    }
}

fn env_string(name: &str, default: String) -> String {
    std::env::var(name).unwrap_or(default)
}

fn env_i32(name: &str, default: i32) -> i32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}
