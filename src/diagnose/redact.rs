//! Per-report pseudonyms. Never serialize the lookup tables.
use std::{collections::HashMap, net::IpAddr, sync::LazyLock};

use regex::{Captures, Regex};
use serde_json::Value;

#[derive(Default)]
pub(super) struct Redactor {
    devices: HashMap<String, String>,
    macs: HashMap<String, String>,
    ips: HashMap<IpAddr, String>,
    other_ids: HashMap<String, String>,
}

fn alias<K: Eq + std::hash::Hash>(table: &mut HashMap<K, String>, key: K, kind: &str) -> String {
    let next = table.len() + 1;
    table
        .entry(key)
        .or_insert_with(|| format!("<{kind}_{next}>"))
        .clone()
}

fn device_key(s: &str) -> String {
    if s.len() == 25 && s.as_bytes()[8] == b'-' {
        s.replace('-', "").to_ascii_lowercase()
    } else {
        s.to_ascii_lowercase()
    }
}

fn mac_key(s: &str) -> String {
    let mut key = String::with_capacity(12);
    for part in s.split([':', '-', ' ', '.']) {
        if part.len() == 1 {
            key.push('0');
        }
        key.push_str(part);
    }
    key.make_ascii_lowercase();
    key
}

impl Redactor {
    pub(super) fn report(&mut self, data: &Value) -> Value {
        let mut copy = data.clone();
        // Learn IDs first: a log, argument or path can precede its structured
        // source, and usbmuxd accepts serials outside the usual UDID formats.
        self.fields(&mut copy);
        self.strings(&mut copy);
        copy
    }

    fn device(&mut self, s: &str) -> String {
        let key = device_key(s);
        let standard = matches!(key.len(), 24 | 40) && key.bytes().all(|b| b.is_ascii_hexdigit());
        let id = alias(&mut self.devices, key, "DEVICE");
        if !standard {
            self.other_ids.insert(s.to_ascii_lowercase(), id.clone());
        }
        id
    }

    fn fields(&mut self, value: &mut Value) {
        match value {
            Value::Object(obj) => {
                let interface = obj
                    .get("InterfaceIndex")
                    .and_then(Value::as_u64)
                    .and_then(|n| n.try_into().ok())
                    .unwrap_or(0);
                for (key, v) in obj {
                    match (key.as_str(), &mut *v) {
                        (
                            "udid" | "selected_udid" | "IPH_UDID" | "SerialNumber"
                            | "UniqueDeviceID",
                            Value::String(s),
                        ) if !s.is_empty() => {
                            *v = Value::String(self.device(s));
                        }
                        ("WiFiAddress", Value::String(s)) if !s.is_empty() => {
                            *v = Value::String(alias(&mut self.macs, mac_key(s), "MAC"));
                        }
                        ("WiFiAddress", Value::Array(_)) => {
                            *v = Value::String("<REDACTED>".into());
                        }
                        ("NetworkAddress", _) => {
                            // plist Data is an array of bytes, not an IP literal.
                            // Never pass through malformed or unsupported encodings.
                            let address = serde_json::from_value::<Vec<u8>>(v.take())
                                .ok()
                                .and_then(|bytes| {
                                    crate::device::discovery::network_address(&bytes, interface)
                                        .ok()
                                });
                            *v = Value::String(match address {
                                Some(addr) => alias(&mut self.ips, addr.ip, "IP"),
                                None => "<REDACTED>".into(),
                            });
                        }
                        ("args", Value::Array(args)) => self.arguments(args),
                        _ => self.fields(v),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.fields(v)),
            _ => {}
        }
    }

    fn arguments(&mut self, args: &mut [Value]) {
        let mut next_udid = false;
        for arg in args {
            let Value::String(s) = arg else { continue };
            if next_udid {
                *s = self.device(s);
                next_udid = false;
            } else if let Some(id) = s.strip_prefix("--udid=") {
                *s = format!("--udid={}", self.device(id));
            } else {
                next_udid = s == "--udid";
            }
        }
    }

    fn strings(&mut self, value: &mut Value) {
        match value {
            Value::Object(obj) => obj.values_mut().for_each(|v| self.strings(v)),
            Value::Array(items) => items.iter_mut().for_each(|v| self.strings(v)),
            Value::String(s) => *s = self.text(s),
            _ => {}
        }
    }

    fn text(&mut self, text: &str) -> String {
        // Keep ports, IPv6 zones and CIDR prefixes. Parse IPv6 candidates
        // to give expanded and compressed forms the same alias.
        static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?ix-u)
            (?P<udid> [a-f0-9]{40} | [a-f0-9]{8}-?[a-f0-9]{16} )
          | (?P<ip>
                (?:[a-f0-9]{1,4}:){7}[a-f0-9]{1,4}
              | (?:[a-f0-9]{1,4}:){6}(?:[0-9]{1,3}\.){3}[0-9]{1,3}
              | (?:\b[a-f0-9]{1,4}(?::[a-f0-9]{1,4}){0,6}|\B)::
                (?:(?:[a-f0-9]{1,4}:){0,6}(?:(?:[0-9]{1,3}\.){3}[0-9]{1,3}|[a-f0-9]{1,4}\b))?
              | (?:[0-9]{1,3}\.){3}[0-9]{1,3}
            )
          | [a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12} # UUID, not a compact MAC
          | (?:\b|_) (?P<mac>
                (?:[a-f0-9]{1,2}:){5}[a-f0-9]{1,2}
              | (?:[a-f0-9]{2}-){5}[a-f0-9]{2}
              | (?:[a-f0-9]{2}\x20){5}[a-f0-9]{2}\b
              | (?:[a-f0-9]{4}\.){2}[a-f0-9]{4}\b
              | [a-f0-9]{12}\b
            )
        ",
            )
            .unwrap()
        });
        let masked = TOKENS.replace_all(text, |caps: &Captures| {
            let s = &caps[0];
            if caps.name("udid").is_some() {
                return self.device(s);
            }
            if let Some(mac) = caps.name("mac") {
                let id = alias(&mut self.macs, mac_key(mac.as_str()), "MAC");
                return if s.starts_with('_') {
                    format!("_{id}")
                } else {
                    id
                };
            }
            if let Ok(ip) = s.parse::<IpAddr>() {
                return alias(&mut self.ips, ip, "IP");
            }
            s.to_owned()
        });
        if self.other_ids.is_empty() {
            return masked.into_owned();
        }

        // Match nonstandard serials only after protecting network addresses.
        // Short IDs and ordinary words like "wifi" need explicit device context.
        static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i-u)[a-z0-9_-]+").unwrap());
        WORD.replace_all(&masked, |caps: &Captures| {
            let token = caps.get(0).unwrap();
            let s = token.as_str();
            let Some(id) = self.other_ids.get(&s.to_ascii_lowercase()) else {
                return s.to_owned();
            };
            let before = &masked[..token.start()];
            let after = &masked[token.end()..];
            let distinctive = s.len() >= 8 && s.bytes().any(|b| !b.is_ascii_alphabetic());
            if distinctive
                || before.ends_with("device ")
                || before.ends_with("daemon for ")
                || before.ends_with("candidates for ")
                || before.ends_with("--udid ")
                || before.ends_with("--udid=")
                || before.trim_end_matches(['"', ' ', ':']).ends_with("udid")
                || after.starts_with(".log")
            {
                id.clone()
            } else {
                s.to_owned()
            }
        })
        .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aliases_are_shared_across_fields_free_text_and_checkpoints_only() {
        let mut redactor = Redactor::default();
        let first = json!({
            "error": "failed on test-phone at 192.0.2.17:62078, via 02-AB-CD-EF-11-22",
            "selected_udid": "TEST-PHONE",
            "WiFiAddress": "02:ab:cd:ef:11:22",
            "NetworkAddress": [16,2,0,0,192,0,2,17,0,0,0,0,0,0,0,0],
            "args": ["--udid=second-phone", "connect", "--ip", "192.0.2.17"],
            "logs": [{"text": "second-phone 02abcdef1122 TEST-PHONE.log"}],
        });
        let copy = redactor.report(&first);
        assert_eq!(first["selected_udid"], "TEST-PHONE");
        assert_eq!(
            copy["error"],
            "failed on <DEVICE_1> at <IP_1>:62078, via <MAC_1>"
        );
        assert_eq!(copy["NetworkAddress"], "<IP_1>");
        assert_eq!(copy["args"][0], "--udid=<DEVICE_2>");
        assert_eq!(copy["args"][3], "<IP_1>");
        assert_eq!(copy["logs"][0]["text"], "<DEVICE_2> <MAC_1> <DEVICE_1>.log");
        let later =
            json!({"udid":"second-phone", "address":"198.51.100.9", "NetworkAddress":[1,2,3]});
        let copy = redactor.report(&later);
        assert_eq!(copy["udid"], "<DEVICE_2>");
        assert_eq!(copy["address"], "<IP_2>");
        assert_eq!(copy["NetworkAddress"], "<REDACTED>");
        assert_eq!(Redactor::default().report(&later)["udid"], "<DEVICE_1>");
        let command = json!({"args": ["--udid", "some_other_id", "devices"], "stderr": "missing some_other_id"});
        let copy = redactor.report(&command);
        assert_eq!(copy["args"][1], "<DEVICE_3>");
        assert_eq!(copy["stderr"], "missing <DEVICE_3>");
    }

    #[test]
    fn recognizes_unlisted_devices_in_captured_output() {
        let mut r = Redactor::default();
        assert_eq!(
            r.text("00000000-ABCDEF0012345678.log 00000000abcdef0012345678 0123456789abcdef0123456789abcdef01234567"),
            "<DEVICE_1>.log <DEVICE_1> <DEVICE_2>"
        );
        assert_eq!(
            r.text("02:AB:CD:EF:11:22@Phone 02-ab-cd-ef-11-22 02:ab:cd:ef:11:23"),
            "<MAC_1>@Phone <MAC_1> <MAC_2>"
        );
        assert_eq!(
            r.text("2:ab:cd:ef:11:22 02 ab cd ef 11 22 02ab.cdef.1122"),
            "<MAC_1> <MAC_1> <MAC_1>"
        );
        assert_eq!(r.text("raw_02:ab:cd:ef:11:22"), "raw_<MAC_1>");
        assert_eq!(r.text("failed:02:ab:cd:ef:11:22"), "failed:<MAC_1>");
        let timestamp = "2026-12-22T12:34:56Z 12:34:56.123 27.0.1 iphone_cli::device::conn";
        assert_eq!(r.text(timestamp), timestamp);
    }

    #[test]
    fn error_punctuation_does_not_expose_compressed_ipv6() {
        let mut r = Redactor::default();
        assert_eq!(
            r.text("connect 2001:db8::abcd: connection refused, ::1: timeout"),
            "connect <IP_1>: connection refused, <IP_2>: timeout"
        );
        assert_eq!(r.text("2001:db8::abcd:62078"), "<IP_1>:62078");
        assert_eq!(r.text("2001:db8::"), "<IP_3>");
    }

    #[test]
    fn compact_macs_are_protected_from_the_first_checkpoint() {
        let mut r = Redactor::default();
        assert_eq!(r.text("02abcdef1122@phone"), "<MAC_1>@phone");
        assert_eq!(r.text("02abcdef1122 02:ab:cd:ef:11:22"), "<MAC_1> <MAC_1>");
        let uuid = "12345678-1234-1234-1234-abcdef012345";
        assert_eq!(r.text(uuid), uuid);
    }

    #[test]
    fn ambiguous_ids_do_not_change_addresses_or_transport_names() {
        let mut r = Redactor::default();
        let out = r.report(&json!({
            "selected_udid": "1", "args": ["--udid", "wifi"], "connection": "wifi",
            "error": "device 1 is not connected at 192.0.2.1:1",
            "text": r#"{"udid":"wifi","connection":"wifi"}"#,
            "daemon_logs": [{"text": "daemon for wifi listening, build 0.1.20"}],
            "path": "/tmp/1.log",
        }));
        assert_eq!(out["selected_udid"], "<DEVICE_1>");
        assert_eq!(out["args"][1], "<DEVICE_2>");
        assert_eq!(out["connection"], "wifi");
        assert_eq!(
            out["error"],
            "device <DEVICE_1> is not connected at <IP_1>:1"
        );
        assert_eq!(out["text"], r#"{"udid":"<DEVICE_2>","connection":"wifi"}"#);
        assert_eq!(
            out["daemon_logs"][0]["text"],
            "daemon for <DEVICE_2> listening, build 0.1.20"
        );
        assert_eq!(out["path"], "/tmp/<DEVICE_1>.log");
    }

    #[test]
    fn addresses_keep_ports_interfaces_and_network_prefixes() {
        let mut r = Redactor::default();
        assert_eq!(
            r.text("192.0.2.1/24 tcp:192.0.2.1:44"),
            "<IP_1>/24 tcp:<IP_1>:44"
        );
        assert_eq!(
            r.text("[fe80::1%12]:62078 FE80:0:0:0:0:0:0:1%en0"),
            "[<IP_2>%12]:62078 <IP_2>%en0"
        );
        assert_eq!(
            r.text("2001:db8::ff:1/64 ::1 ::ffff:192.0.2.1"),
            "<IP_3>/64 <IP_4> <IP_5>"
        );
        assert_eq!(r.text("2001:db8:1:2:3:4:5::"), "<IP_6>");
    }
}
