//! An invitation to a room: one line a person sends to another, `filmcraft://host:port#key`.
//!
//! The key is in the fragment, which a browser or a mail program that turns the line into a link
//! does not send anywhere. Anyone who has the invitation can read and change the project.

/// The scheme of an invitation.
pub const SCHEME: &str = "filmcraft://";

/// The port a room listens on unless it is told another.
pub const DEFAULT_PORT: u16 = 9900;

/// Where a room is and what it asks of whoever joins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    /// `host:port`, as a connection takes it.
    pub relay: String,
    /// The room key, when the room has one.
    pub key: Option<String>,
}

impl Invite {
    /// The invitation for the room at `relay` (`host` or `host:port`).
    pub fn new(relay: &str, key: Option<&str>) -> Result<Self, String> {
        Ok(Self { relay: relay_address(relay)?, key: key.map(str::trim).filter(|k| !k.is_empty()).map(str::to_string) })
    }

    /// Read what someone pasted: an invitation, with or without its scheme, with any space around it.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let rest = text.strip_prefix(SCHEME).unwrap_or(text);
        if rest.contains("://") {
            return Err("this is not an invitation: one starts with filmcraft://".into());
        }
        let (relay, key) = match rest.split_once('#') {
            Some((relay, key)) => (relay, Some(unescape(key)?)),
            None => (rest, None),
        };
        Self::new(relay.trim_end_matches('/'), key.as_deref())
    }

    /// The line to send.
    pub fn link(&self) -> String {
        match &self.key {
            Some(key) => format!("{SCHEME}{}#{}", self.relay, escape(key)),
            None => format!("{SCHEME}{}", self.relay),
        }
    }
}

/// `host:port` from `host` or `host:port` (an IPv6 host in brackets), or why it is not an address.
pub fn relay_address(text: &str) -> Result<String, String> {
    let text = text.trim();
    let (host, port) = match text.rsplit_once(':') {
        // `[::1]` alone ends with a bracket: its colons are the host's
        Some((host, port)) if !port.ends_with(']') => (host, Some(port)),
        _ => (text, None),
    };
    let port = match port {
        Some(port) => {
            port.parse::<u16>().ok().filter(|p| *p != 0).ok_or_else(|| format!("“{port}” is not a port: a room's address ends like :{DEFAULT_PORT}"))?
        }
        None => DEFAULT_PORT,
    };
    let plain = host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    let bracketed = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .is_some_and(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.' | '%')));
    if host.is_empty() || host.len() > 253 || !(plain || bracketed) {
        return Err("a room's address is a computer's name or number and a port, like example.org:9900".into());
    }
    Ok(format!("{host}:{port}"))
}

/// The key with everything but letters, digits and `-._~` percent-encoded.
fn escape(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn unescape(key: &str) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(key.len());
    let mut rest = key.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        if byte == b'%' {
            let code = after.get(..2).and_then(|hex| std::str::from_utf8(hex).ok()).and_then(|hex| u8::from_str_radix(hex, 16).ok());
            bytes.push(code.ok_or("the invitation's key is cut short")?);
            rest = after.get(2..).unwrap_or_default();
        } else {
            bytes.push(byte);
            rest = after;
        }
    }
    String::from_utf8(bytes).map_err(|_| "the invitation's key is not text".to_string())
}
