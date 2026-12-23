//! ThinkPad Mode key (F8) presses from the kernel's `acpi_event` generic netlink group.
//!
//! `/sys/firmware/acpi/platform_profile` also changes on firmware, AC, and TuneD transitions, so
//! a change there does not prove that a key was pressed. `thinkpad_acpi` multicasts the hotkey
//! code itself only for a real key press.

use std::mem;
use std::os::fd::RawFd;

const NLMSG_HDR_LEN: usize = 16;
const GENL_HDR_LEN: usize = 4;
const NLA_HDR_LEN: usize = 4;
const NLA_TYPE_MASK: u16 = 0x3fff;

const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_MCAST_GROUPS: u16 = 7;
const CTRL_ATTR_MCAST_GRP_NAME: u16 = 1;
const CTRL_ATTR_MCAST_GRP_ID: u16 = 2;

const ACPI_FAMILY: &[u8] = b"acpi_event\0";
const ACPI_GROUP: &[u8] = b"acpi_mc_group\0";
const ACPI_GENL_ATTR_EVENT: u16 = 1;

/// `struct acpi_genl_event`: device_class[20], bus_id[15], padding, u32 type, u32 data.
const EVENT_CLASS_LEN: usize = 20;
const EVENT_DATA_OFFSET: usize = 40;
const HOTKEY_CLASS: &[u8] = b"ibm/hotkey";
/// `TP_HKEY_EV_PROFILE_TOGGLE` (2024 systems) and `TP_HKEY_EV_PROFILE_TOGGLE2` (2025+).
const MODE_KEY_CODES: [u32; 2] = [0x131f, 0x1401];

fn u16_at(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(buf.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn align4(len: usize) -> usize {
    (len + 3) & !3
}

/// Split a buffer into `(message type, payload)` pairs, stopping at the first malformed one.
fn messages(mut buf: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    while let (Some(len), Some(kind)) = (u32_at(buf, 0), u16_at(buf, 4)) {
        let len = len as usize;
        if len < NLMSG_HDR_LEN || len > buf.len() {
            break;
        }
        out.push((kind, &buf[NLMSG_HDR_LEN..len]));
        buf = buf.get(align4(len)..).unwrap_or_default();
    }
    out
}

/// Split a buffer into `(attribute type, payload)` pairs, stopping at the first malformed one.
fn attrs(mut buf: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    while let (Some(len), Some(kind)) = (u16_at(buf, 0), u16_at(buf, 2)) {
        let len = len as usize;
        if len < NLA_HDR_LEN || len > buf.len() {
            break;
        }
        out.push((kind & NLA_TYPE_MASK, &buf[NLA_HDR_LEN..len]));
        buf = buf.get(align4(len)..).unwrap_or_default();
    }
    out
}

fn find<'a>(attrs: &[(u16, &'a [u8])], kind: u16) -> Option<&'a [u8]> {
    attrs.iter().find(|(k, _)| *k == kind).map(|(_, v)| *v)
}

fn family_request() -> Vec<u8> {
    let attr_len = NLA_HDR_LEN + ACPI_FAMILY.len();
    let total = NLMSG_HDR_LEN + GENL_HDR_LEN + align4(attr_len);
    let mut req = Vec::with_capacity(total);
    req.extend((total as u32).to_ne_bytes());
    req.extend(GENL_ID_CTRL.to_ne_bytes());
    req.extend((libc::NLM_F_REQUEST as u16).to_ne_bytes());
    req.extend(1u32.to_ne_bytes());
    req.extend(0u32.to_ne_bytes());
    req.extend([CTRL_CMD_GETFAMILY, 1, 0, 0]);
    req.extend((attr_len as u16).to_ne_bytes());
    req.extend(CTRL_ATTR_FAMILY_NAME.to_ne_bytes());
    req.extend(ACPI_FAMILY);
    req.resize(total, 0);
    req
}

/// Extract `(family id, multicast group id)` from a `CTRL_CMD_GETFAMILY` reply.
fn parse_family_reply(buf: &[u8]) -> Option<(u16, u32)> {
    let (_, payload) = messages(buf)
        .into_iter()
        .find(|(kind, _)| *kind == GENL_ID_CTRL)?;
    let top = attrs(payload.get(GENL_HDR_LEN..)?);
    let family = u16_at(find(&top, CTRL_ATTR_FAMILY_ID)?, 0)?;
    let group = attrs(find(&top, CTRL_ATTR_MCAST_GROUPS)?)
        .into_iter()
        .map(|(_, group)| attrs(group))
        .find(|g| find(g, CTRL_ATTR_MCAST_GRP_NAME) == Some(ACPI_GROUP))?;
    Some((family, u32_at(find(&group, CTRL_ATTR_MCAST_GRP_ID)?, 0)?))
}

fn contains_mode_key(buf: &[u8], family: u16) -> bool {
    messages(buf)
        .into_iter()
        .filter(|(kind, _)| *kind == family)
        .filter_map(|(_, payload)| find(&attrs(payload.get(GENL_HDR_LEN..)?), ACPI_GENL_ATTR_EVENT))
        .any(|event| {
            let class = event.get(..EVENT_CLASS_LEN).unwrap_or_default();
            class.split(|&b| b == 0).next() == Some(HOTKEY_CLASS)
                && u32_at(event, EVENT_DATA_OFFSET).is_some_and(|c| MODE_KEY_CODES.contains(&c))
        })
}

pub struct ModeKeySocket {
    fd: RawFd,
    family: u16,
}

impl ModeKeySocket {
    /// Subscribe to ACPI events. `None` if the kernel does not provide them.
    pub fn open() -> Option<Self> {
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_GENERIC,
            )
        };
        if fd < 0 {
            return None;
        }
        // Owns the fd from here on, so every early return closes it.
        let mut socket = Self { fd, family: 0 };
        let mut addr: libc::sockaddr_nl = unsafe { mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        let bound = unsafe {
            libc::bind(
                fd,
                &addr as *const _ as *const libc::sockaddr,
                mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if bound != 0 {
            return None;
        }
        let req = family_request();
        let sent = unsafe { libc::send(fd, req.as_ptr() as *const libc::c_void, req.len(), 0) };
        if sent != req.len() as isize {
            return None;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 1000) } <= 0 {
            return None;
        }
        let mut buf = [0u8; 8192];
        let n = socket.recv(&mut buf)?;
        let (family, group) = parse_family_reply(&buf[..n])?;
        socket.family = family;
        let joined = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_NETLINK,
                libc::NETLINK_ADD_MEMBERSHIP,
                &group as *const u32 as *const libc::c_void,
                mem::size_of::<u32>() as libc::socklen_t,
            )
        };
        (joined == 0).then_some(socket)
    }

    pub fn fd(&self) -> RawFd {
        self.fd
    }

    fn recv(&self, buf: &mut [u8]) -> Option<usize> {
        let n = unsafe { libc::recv(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        (n > 0).then_some(n as usize)
    }

    /// Drain queued events and report whether a Mode key press was among them.
    pub fn take_mode_key(&self) -> bool {
        let mut buf = [0u8; 8192];
        let mut pressed = false;
        while let Some(n) = self.recv(&mut buf) {
            pressed |= contains_mode_key(&buf[..n], self.family);
        }
        pressed
    }
}

impl Drop for ModeKeySocket {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(kind: u16, payload: &[u8]) -> Vec<u8> {
        let len = NLA_HDR_LEN + payload.len();
        let mut out = (len as u16).to_ne_bytes().to_vec();
        out.extend(kind.to_ne_bytes());
        out.extend(payload);
        out.resize(align4(len), 0);
        out
    }

    fn message(kind: u16, body: &[u8]) -> Vec<u8> {
        let len = NLMSG_HDR_LEN + GENL_HDR_LEN + body.len();
        let mut out = (len as u32).to_ne_bytes().to_vec();
        out.extend(kind.to_ne_bytes());
        out.resize(NLMSG_HDR_LEN + GENL_HDR_LEN, 0);
        out.extend(body);
        out
    }

    fn event(family: u16, class: &[u8], code: u32) -> Vec<u8> {
        let mut ev = vec![0u8; 44];
        ev[..class.len()].copy_from_slice(class);
        ev[36..40].copy_from_slice(&0x80u32.to_ne_bytes());
        ev[40..44].copy_from_slice(&code.to_ne_bytes());
        message(family, &attr(ACPI_GENL_ATTR_EVENT, &ev))
    }

    #[test]
    fn only_mode_key_codes_from_the_hotkey_device_match() {
        assert!(contains_mode_key(&event(32, b"ibm/hotkey", 0x1401), 32));
        assert!(contains_mode_key(&event(32, b"ibm/hotkey", 0x131f), 32));
        // AC adapter and thermal table changes are not key presses.
        assert!(!contains_mode_key(&event(32, b"ibm/hotkey", 0x6040), 32));
        assert!(!contains_mode_key(&event(32, b"ibm/hotkey", 0x6030), 32));
        assert!(!contains_mode_key(&event(32, b"ac_adapter", 0x1401), 32));
        assert!(!contains_mode_key(&event(33, b"ibm/hotkey", 0x1401), 32));

        let mut batch = event(32, b"ac_adapter", 1);
        batch.extend(event(32, b"ibm/hotkey", 0x1401));
        assert!(contains_mode_key(&batch, 32));
    }

    #[test]
    fn truncated_input_never_matches_or_panics() {
        let full = event(32, b"ibm/hotkey", 0x1401);
        for len in 0..full.len() {
            assert!(!contains_mode_key(&full[..len], 32));
        }
        assert!(!contains_mode_key(&[0u8; 64], 32));
    }

    #[test]
    fn family_reply_yields_family_and_group_ids() {
        let mut group = attr(CTRL_ATTR_MCAST_GRP_ID, &12u32.to_ne_bytes());
        group.extend(attr(CTRL_ATTR_MCAST_GRP_NAME, ACPI_GROUP));
        let mut body = attr(CTRL_ATTR_FAMILY_NAME, ACPI_FAMILY);
        body.extend(attr(CTRL_ATTR_FAMILY_ID, &32u16.to_ne_bytes()));
        body.extend(attr(CTRL_ATTR_MCAST_GROUPS, &attr(1, &group)));
        assert_eq!(
            parse_family_reply(&message(GENL_ID_CTRL, &body)),
            Some((32, 12))
        );
        assert_eq!(parse_family_reply(&message(2, &body)), None);
    }

    #[test]
    fn family_request_is_well_formed() {
        let req = family_request();
        let msgs = messages(&req);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].0, GENL_ID_CTRL);
        let top = attrs(&msgs[0].1[GENL_HDR_LEN..]);
        assert_eq!(find(&top, CTRL_ATTR_FAMILY_NAME), Some(ACPI_FAMILY));
    }
}
