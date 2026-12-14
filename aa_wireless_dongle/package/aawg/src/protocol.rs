use std::io::{self, Read, Write};

use crate::config::WifiInfo;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u16)]
pub enum MessageId {
    WifiStartRequest = 1,
    WifiInfoRequest = 2,
    WifiInfoResponse = 3,
    WifiVersionRequest = 4,
    WifiVersionResponse = 5,
    WifiConnectStatus = 6,
    WifiStartResponse = 7,
}

impl MessageId {
    fn from_raw(value: u16) -> Option<Self> {
        match value {
            1 => Some(Self::WifiStartRequest),
            2 => Some(Self::WifiInfoRequest),
            3 => Some(Self::WifiInfoResponse),
            4 => Some(Self::WifiVersionRequest),
            5 => Some(Self::WifiVersionResponse),
            6 => Some(Self::WifiConnectStatus),
            7 => Some(Self::WifiStartResponse),
            _ => None,
        }
    }
}

pub fn send_wifi_start_request<W: Write>(writer: &mut W, wifi: &WifiInfo) -> io::Result<()> {
    let mut payload = Vec::new();
    put_string_field(&mut payload, 1, &wifi.ip_address)?;
    put_varint_field(&mut payload, 2, wifi.port as i64 as u64);
    send_message(writer, MessageId::WifiStartRequest, &payload)
}

pub fn send_wifi_info_response<W: Write>(writer: &mut W, wifi: &WifiInfo) -> io::Result<()> {
    let mut payload = Vec::new();
    put_string_field(&mut payload, 1, &wifi.ssid)?;
    put_string_field(&mut payload, 2, &wifi.key)?;
    put_string_field(&mut payload, 3, &wifi.bssid)?;
    put_varint_field(&mut payload, 4, 8);
    put_varint_field(&mut payload, 5, 1);
    send_message(writer, MessageId::WifiInfoResponse, &payload)
}

pub fn read_message<R: Read>(reader: &mut R) -> io::Result<MessageId> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let length = usize::from(u16::from_be_bytes([header[0], header[1]]));
    let message_id = u16::from_be_bytes([header[2], header[3]]);
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    MessageId::from_raw(message_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown message id {message_id}"),
        )
    })
}

fn send_message<W: Write>(writer: &mut W, message_id: MessageId, payload: &[u8]) -> io::Result<()> {
    let length = u16::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "message payload too large"))?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(&(message_id as u16).to_be_bytes())?;
    writer.write_all(payload)
}

fn put_string_field(output: &mut Vec<u8>, field: u8, value: &str) -> io::Result<()> {
    output.push(field << 3 | 2);
    let length = u32::try_from(value.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "string too large"))?;
    put_varint(output, u64::from(length));
    output.extend_from_slice(value.as_bytes());
    Ok(())
}

fn put_varint_field(output: &mut Vec<u8>, field: u8, value: u64) {
    output.push(field << 3);
    put_varint(output, value);
}

fn put_varint(output: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        output.push((value as u8) | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn wifi_start_request_uses_expected_wire_format() {
        let wifi = WifiInfo {
            ssid: String::new(),
            key: String::new(),
            bssid: String::new(),
            ip_address: "10.0.0.1".to_owned(),
            port: 5288,
        };
        let mut bytes = Vec::new();
        send_wifi_start_request(&mut bytes, &wifi).unwrap();
        assert_eq!(&bytes[..4], &[0, 13, 0, 1]);
        assert_eq!(
            &bytes[4..],
            &[0x0a, 8, b'1', b'0', b'.', b'0', b'.', b'0', b'.', b'1', 0x10, 0xa8, 0x29]
        );
    }

    #[test]
    fn reads_message_id_and_discards_payload() {
        let mut input = Cursor::new([0, 2, 0, 2, 0xaa, 0xbb]);
        assert_eq!(
            read_message(&mut input).unwrap(),
            MessageId::WifiInfoRequest
        );
    }

    #[test]
    fn wifi_info_response_matches_proto_field_numbers_and_values() {
        let wifi = WifiInfo {
            ssid: "ssid".to_owned(),
            key: "key".to_owned(),
            bssid: "mac".to_owned(),
            ip_address: String::new(),
            port: 0,
        };
        let mut bytes = Vec::new();
        send_wifi_info_response(&mut bytes, &wifi).unwrap();
        assert_eq!(&bytes[..4], &[0, 20, 0, 3]);
        assert_eq!(
            &bytes[4..],
            &[
                0x0a, 4, b's', b's', b'i', b'd', 0x12, 3, b'k', b'e', b'y', 0x1a, 3, b'm', b'a',
                b'c', 0x20, 8, 0x28, 1
            ]
        );
    }
}
