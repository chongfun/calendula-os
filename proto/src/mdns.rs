//! A small RFC 6762 mDNS responder: one host name, one IPv4 address.
//!
//! Sans-IO: parses packets received on 224.0.0.251:5353 and encodes replies
//! into the caller's buffer. The firmware owns the socket; host tests drive
//! everything here with byte slices.
//!
//! The name is a single label under `.local`. Nothing here allocates, and
//! every length and compression pointer in a packet is treated as hostile.

pub const MULTICAST_IP: [u8; 4] = [224, 0, 0, 251];
pub const PORT: u16 = 5353;
/// The longest label this answers to.
pub const MAX_LABEL: usize = 32;
/// Room for any packet encoded here: a header, the name twice over, a
/// question and two records.
pub const MAX_REPLY: usize = 12 + (MAX_LABEL + 8 + 4) + 2 * (MAX_LABEL + 8 + 10) + 8;

const HEADER: usize = 12;
const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_NSEC: u16 = 47;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CLASS_ANY: u16 = 255;
/// In a question, "a unicast reply will do" (5.4). In a record, "forget what
/// you had for this name" (10.2).
const CLASS_TOP_BIT: u16 = 0x8000;
const TTL_SECS: u32 = 120;
/// What a resolver that is not speaking mDNS may keep (6.7).
const LEGACY_TTL_SECS: u32 = 10;
/// Every encoded packet starts its one copy of the name here.
const NAME_POINTER: [u8; 2] = [0xC0, HEADER as u8];
/// An NSEC type bitmap: window 0, one byte long, with only A set.
const ONLY_A: [u8; 3] = [0, 1, 0x40];
const MAX_POINTER_JUMPS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// To the multicast group, for everyone's cache.
    Multicast,
    /// Back to where the question came from.
    Unicast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    pub len: usize,
    pub target: Target,
}

/// Ask whether anyone holds `label` already, before using it (8.1). The
/// address we mean to give it goes along, so that two devices asking at once
/// can tell which of them has it (8.2).
pub fn encode_probe(label: &str, ip: [u8; 4], out: &mut [u8]) -> Option<usize> {
    let mut packet = Packet::start(out, 0, 0, 1, 0, 1, 0)?;
    packet.name(label)?;
    packet.u16(TYPE_ANY)?;
    packet.u16(CLASS_IN | CLASS_TOP_BIT)?;
    packet.bytes(&NAME_POINTER)?;
    packet.record(TYPE_A, CLASS_IN, TTL_SECS, &ip)?;
    Some(packet.at)
}

/// Tell the network the name is ours now (8.3).
pub fn encode_announcement(label: &str, ip: [u8; 4], out: &mut [u8]) -> Option<usize> {
    encode_records(label, Some(ip), true, out)
}

/// Whether `packet` means `label` is not ours to take: another device saying
/// it is its own, or one asking for it at the same time and winning the
/// tie-break. A record giving `ip`, our own address, is not a rival.
pub fn names_a_rival(packet: &[u8], label: &str, ip: [u8; 4]) -> bool {
    rival(packet, label, ip).unwrap_or(false)
}

fn rival(packet: &[u8], label: &str, ip: [u8; 4]) -> Option<bool> {
    let header = packet.get(..HEADER)?;
    let is_response = match header[2] & 0xF8 {
        0x80 => true,
        0x00 => false,
        _ => return Some(false),
    };
    let mut at = HEADER;
    for _ in 0..be16(packet, 4)? {
        at = match_name(packet, at, label)?.1.checked_add(4)?;
    }
    let answers = u32::from(be16(packet, 6)?);
    let proposed = answers..answers + u32::from(be16(packet, 8)?);
    let records = proposed.end + u32::from(be16(packet, 10)?);
    // The first of a rival's proposed records in the standard's order, which
    // is the one that meets our only record.
    let mut first: Option<(u16, u16, &[u8])> = None;
    for index in 0..records {
        let (ours, next) = match_name(packet, at, label)?;
        let kind = be16(packet, next)?;
        let class = be16(packet, next + 2)? & !CLASS_TOP_BIT;
        let data = next + 10;
        let len = usize::from(be16(packet, next + 8)?);
        let value = packet.get(data..data + len)?;
        // Any record is a claim to the name, apart from the two we send and
        // one with no life left, which is its holder letting go (10.1).
        let withdrawn = packet.get(next + 4..next + 8)? == [0; 4];
        let not_ours = kind != TYPE_NSEC && (kind, value) != (TYPE_A, &ip[..]);
        if ours && is_response && class == CLASS_IN && not_ours && !withdrawn {
            return Some(true);
        }
        if ours && !is_response && proposed.contains(&index) {
            let record = (class, kind, value);
            first = Some(first.map_or(record, |held| held.min(record)));
        }
        at = data + len;
    }
    // The later record in the order keeps the name (8.2.1).
    Some(first.is_some_and(|theirs| theirs > (CLASS_IN, TYPE_A, &ip[..])))
}

/// The answer to one received packet, if it asks about `label`.
///
/// `src_port` tells mDNS askers from plain DNS resolvers, which
/// need their question echoed and a short lifetime (6.7).
pub fn handle_query(
    packet: &[u8],
    src_port: u16,
    label: &str,
    ip: [u8; 4],
    out: &mut [u8],
) -> Option<Reply> {
    let header = packet.get(..HEADER)?;
    // A question, standard opcode.
    if header[2] & 0xF8 != 0 {
        return None;
    }
    let mut at = HEADER;
    let mut address = None;
    let mut only_v6 = None;
    let mut multicast = false;
    for _ in 0..be16(packet, 4)? {
        let (ours, next) = match_name(packet, at, label)?;
        let kind = be16(packet, next)?;
        let class = be16(packet, next + 2)?;
        at = next + 4;
        if !ours || !matches!(class & !CLASS_TOP_BIT, CLASS_IN | CLASS_ANY) {
            continue;
        }
        match kind {
            TYPE_A | TYPE_ANY => address = Some((kind, class & !CLASS_TOP_BIT)),
            TYPE_AAAA => only_v6 = Some((kind, class & !CLASS_TOP_BIT)),
            _ => continue,
        }
        // Multicast the reply unless every question accepts unicast.
        multicast |= class & CLASS_TOP_BIT == 0;
    }
    if src_port != PORT {
        let question = address.or(only_v6)?;
        let ip = address.map(|_| ip);
        let len = encode_legacy(be16(packet, 0)?, question, label, ip, out)?;
        return Some(Reply {
            len,
            target: Target::Unicast,
        });
    }
    if address.is_none() && only_v6.is_none() {
        return None;
    }
    // A question that already lists the answer wants no reply (7.1).
    let known = known_answers(packet, at, label, ip);
    let give_address = address.is_some() && !known.address;
    if !give_address && (only_v6.is_none() || known.only_v4) {
        return None;
    }
    // Asked only for an IPv6 address, the useful answer is that there is
    // none: without it a phone waits out its timeout before trying IPv4.
    let len = encode_records(label, give_address.then_some(ip), !known.only_v4, out)?;
    Some(Reply {
        len,
        target: if multicast {
            Target::Multicast
        } else {
            Target::Unicast
        },
    })
}

/// Which of our records the asker holds, with at least half their life left.
#[derive(Default)]
struct Known {
    address: bool,
    only_v4: bool,
}

/// Read the answers a question lists, which start at `at`. One that cannot be
/// read ends the list, since a spare reply does less harm than a missing one.
fn known_answers(packet: &[u8], mut at: usize, label: &str, ip: [u8; 4]) -> Known {
    let mut known = Known::default();
    for _ in 0..be16(packet, 6).unwrap_or(0) {
        let Some(next) = known_answer(packet, at, label, ip, &mut known) else {
            break;
        };
        at = next;
    }
    known
}

fn known_answer(
    packet: &[u8],
    at: usize,
    label: &str,
    ip: [u8; 4],
    known: &mut Known,
) -> Option<usize> {
    let (ours, next) = match_name(packet, at, label)?;
    let kind = be16(packet, next)?;
    let class = be16(packet, next + 2)? & !CLASS_TOP_BIT;
    let ttl = u32::from(be16(packet, next + 4)?) << 16 | u32::from(be16(packet, next + 6)?);
    let data = next + 10;
    let end = data + usize::from(be16(packet, next + 8)?);
    let value = packet.get(data..end)?;
    if ours && class == CLASS_IN && ttl >= TTL_SECS / 2 {
        match kind {
            TYPE_A => known.address |= value == ip,
            // The next name may be compressed or spelled out.
            TYPE_NSEC => {
                known.only_v4 |= match_name(packet, data, label)
                    .is_some_and(|(ours, bitmap)| ours && packet.get(bitmap..end) == Some(&ONLY_A))
            }
            _ => {}
        }
    }
    Some(end)
}

/// The address record when there is one to give, then for `only_v4` an NSEC
/// record saying that an IPv4 address is all this name has (6.1).
fn encode_records(
    label: &str,
    ip: Option<[u8; 4]>,
    only_v4: bool,
    out: &mut [u8],
) -> Option<usize> {
    let additional = u16::from(ip.is_some() && only_v4);
    let mut packet = Packet::start(out, 0, 0x84, 0, 1, 0, additional)?;
    packet.name(label)?;
    if let Some(ip) = ip {
        packet.record(TYPE_A, CLASS_IN | CLASS_TOP_BIT, TTL_SECS, &ip)?;
        if !only_v4 {
            return Some(packet.at);
        }
        packet.bytes(&NAME_POINTER)?;
    }
    // The next name is itself.
    let [high, low] = NAME_POINTER;
    let [window, len, bits] = ONLY_A;
    let only_a = [high, low, window, len, bits];
    packet.record(TYPE_NSEC, CLASS_IN | CLASS_TOP_BIT, TTL_SECS, &only_a)?;
    Some(packet.at)
}

/// Without an address, the reply plain DNS gives for a name that has no
/// record of the kind asked for: the question, and no answers.
fn encode_legacy(
    id: u16,
    (kind, class): (u16, u16),
    label: &str,
    ip: Option<[u8; 4]>,
    out: &mut [u8],
) -> Option<usize> {
    let mut packet = Packet::start(out, id, 0x84, 1, u16::from(ip.is_some()), 0, 0)?;
    packet.name(label)?;
    packet.u16(kind)?;
    packet.u16(class)?;
    if let Some(ip) = ip {
        packet.bytes(&NAME_POINTER)?;
        packet.record(TYPE_A, CLASS_IN, LEGACY_TTL_SECS, &ip)?;
    }
    Some(packet.at)
}

struct Packet<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl<'a> Packet<'a> {
    fn start(
        out: &'a mut [u8],
        id: u16,
        flags: u8,
        questions: u16,
        answers: u16,
        authority: u16,
        additional: u16,
    ) -> Option<Self> {
        let mut packet = Self { out, at: 0 };
        packet.u16(id)?;
        packet.bytes(&[flags, 0])?;
        packet.u16(questions)?;
        packet.u16(answers)?;
        packet.u16(authority)?;
        packet.u16(additional)?;
        Some(packet)
    }

    fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        self.out
            .get_mut(self.at..self.at + bytes.len())?
            .copy_from_slice(bytes);
        self.at += bytes.len();
        Some(())
    }

    fn u16(&mut self, value: u16) -> Option<()> {
        self.bytes(&value.to_be_bytes())
    }

    fn name(&mut self, label: &str) -> Option<()> {
        if label.is_empty() || label.len() > MAX_LABEL {
            return None;
        }
        self.bytes(&[label.len() as u8])?;
        self.bytes(label.as_bytes())?;
        self.bytes(b"\x05local\0")
    }

    /// Everything of a record after its name.
    fn record(&mut self, kind: u16, class: u16, ttl: u32, data: &[u8]) -> Option<()> {
        self.u16(kind)?;
        self.u16(class)?;
        self.bytes(&ttl.to_be_bytes())?;
        self.u16(data.len() as u16)?;
        self.bytes(data)
    }
}

fn be16(packet: &[u8], at: usize) -> Option<u16> {
    let bytes = packet.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

/// Walk the name at `start`, returning whether it is `label.local` and where
/// it ends. `None` for a name that runs off the packet or around in circles.
fn match_name(packet: &[u8], start: usize, label: &str) -> Option<(bool, usize)> {
    let wanted = [label.as_bytes(), b"local"];
    let mut at = start;
    let mut end = None;
    let mut seen = 0;
    let mut ours = true;
    let mut jumps = 0;
    loop {
        let len = *packet.get(at)?;
        match len & 0xC0 {
            0x00 if len == 0 => {
                return Some((ours && seen == wanted.len(), end.unwrap_or(at + 1)));
            }
            0x00 => {
                let next = at + 1 + usize::from(len);
                let given = packet.get(at + 1..next)?;
                ours &= wanted
                    .get(seen)
                    .is_some_and(|wanted| given.eq_ignore_ascii_case(wanted));
                seen += 1;
                at = next;
            }
            0xC0 => {
                if jumps == MAX_POINTER_JUMPS {
                    return None;
                }
                jumps += 1;
                end = end.or(Some(at + 2));
                at = usize::from(be16(packet, at)? & 0x3FFF);
            }
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    const IP: [u8; 4] = [192, 168, 1, 42];
    const NAME: &str = "calendula";
    const QU: u16 = CLASS_IN | CLASS_TOP_BIT;

    fn wire_name(labels: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for label in labels {
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
        out
    }

    fn query(id: u16, questions: &[(&[&str], u16, u16)]) -> Vec<u8> {
        let mut packet = std::vec![0u8; HEADER];
        packet[..2].copy_from_slice(&id.to_be_bytes());
        packet[5] = questions.len() as u8;
        for (labels, kind, class) in questions {
            packet.extend(wire_name(labels));
            packet.extend(kind.to_be_bytes());
            packet.extend(class.to_be_bytes());
        }
        packet
    }

    fn ask(packet: &[u8], port: u16) -> Option<(Vec<u8>, Target)> {
        let mut out = [0u8; MAX_REPLY];
        let reply = handle_query(packet, port, NAME, IP, &mut out)?;
        Some((out[..reply.len].to_vec(), reply.target))
    }

    fn ours() -> [&'static str; 2] {
        [NAME, "local"]
    }

    #[test]
    fn answers_for_its_name_in_any_letter_case() {
        let (wire, target) = ask(
            &query(0, &[(&["CalenDula", "LOCAL"], TYPE_A, CLASS_IN)]),
            PORT,
        )
        .unwrap();
        assert_eq!(target, Target::Multicast);
        let mut expected = std::vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 1];
        expected.extend(wire_name(&ours()));
        expected.extend([0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 192, 168, 1, 42]);
        // No other kind of address: next name itself, bitmap with only A.
        expected.extend([0xC0, 12, 0, 47, 0x80, 1, 0, 0, 0, 120, 0, 5]);
        expected.extend([0xC0, 12, 0, 1, 0x40]);
        assert_eq!(wire, expected);
    }

    #[test]
    fn answers_a_v6_question_with_there_is_none() {
        let (wire, _) = ask(&query(0, &[(&ours(), TYPE_AAAA, CLASS_IN)]), PORT).unwrap();
        assert_eq!(&wire[4..12], [0, 0, 0, 1, 0, 0, 0, 0]);
        let record = HEADER + wire_name(&ours()).len();
        assert_eq!(&wire[record..record + 2], [0, 47]);
        assert!(!wire.windows(4).any(|bytes| bytes == IP));
        // Both kinds asked together is the usual phone, and gets the address.
        let both = query(
            0,
            &[(&ours(), TYPE_AAAA, CLASS_IN), (&ours(), TYPE_A, CLASS_IN)],
        );
        let (wire, _) = ask(&both, PORT).unwrap();
        assert!(wire.windows(4).any(|bytes| bytes == IP));
    }

    /// Resolvers repeat a question while they hold the answer, and list it.
    #[test]
    fn stays_quiet_when_the_asker_already_has_the_answer() {
        let question = |kinds: &[u16], answers: &[(u16, u32, &[u8])]| {
            let labels = ours();
            let asked: Vec<_> = kinds.iter().map(|&k| (&labels[..], k, CLASS_IN)).collect();
            let mut packet = query(0, &asked);
            packet[7] = answers.len() as u8;
            for (kind, ttl, data) in answers {
                packet.extend([0xC0, 12]);
                packet.extend(kind.to_be_bytes());
                packet.extend(CLASS_IN.to_be_bytes());
                packet.extend(ttl.to_be_bytes());
                packet.extend((data.len() as u16).to_be_bytes());
                packet.extend(*data);
            }
            packet
        };
        let nsec: &[u8] = &[0xC0, 12, 0, 1, 0x40];
        let mut spelled_out = wire_name(&ours());
        spelled_out.extend([0, 1, 0x40]);
        let address = (TYPE_A, 60, &IP[..]);
        for quiet in [
            question(&[TYPE_A], &[address]),
            question(&[TYPE_ANY], &[address]),
            question(&[TYPE_AAAA], &[(TYPE_NSEC, 60, nsec)]),
            question(&[TYPE_AAAA], &[(TYPE_NSEC, 60, &spelled_out)]),
            question(&[TYPE_A, TYPE_AAAA], &[address, (TYPE_NSEC, 120, nsec)]),
        ] {
            assert_eq!(ask(&quiet, PORT), None);
        }
        // Nearly expired, another address, a name with an IPv6 address too,
        // and an answer to something else.
        for asked in [
            question(&[TYPE_A], &[(TYPE_A, 59, &IP)]),
            question(&[TYPE_A], &[(TYPE_A, 120, &[192, 168, 1, 43])]),
            question(&[TYPE_A], &[(TYPE_NSEC, 120, nsec)]),
            question(
                &[TYPE_AAAA],
                &[(TYPE_NSEC, 120, &[0xC0, 12, 0, 4, 0x40, 0, 0, 8])],
            ),
            question(&[TYPE_AAAA], &[address]),
        ] {
            assert!(ask(&asked, PORT).is_some());
        }
        // Holding either half leaves the other to say.
        let (wire, _) = ask(&question(&[TYPE_A, TYPE_AAAA], &[address]), PORT).unwrap();
        assert!(!wire.windows(4).any(|bytes| bytes == IP));
        let (wire, _) = ask(
            &question(&[TYPE_A, TYPE_AAAA], &[(TYPE_NSEC, 120, nsec)]),
            PORT,
        )
        .unwrap();
        let mut expected = std::vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        expected.extend(wire_name(&ours()));
        expected.extend([0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 192, 168, 1, 42]);
        assert_eq!(wire, expected);
        // A list cut short is not taken as holding the answer.
        let whole = question(&[TYPE_A], &[address]);
        for cut in query(0, &[(&ours(), TYPE_A, CLASS_IN)]).len()..whole.len() {
            assert!(ask(&whole[..cut], PORT).is_some(), "cut at {cut}");
        }
    }

    #[test]
    fn replies_privately_only_when_every_question_allows_it() {
        let (_, target) = ask(&query(0, &[(&ours(), TYPE_ANY, QU)]), PORT).unwrap();
        assert_eq!(target, Target::Unicast);
        let mixed = query(0, &[(&ours(), TYPE_A, QU), (&ours(), TYPE_AAAA, CLASS_IN)]);
        assert_eq!(ask(&mixed, PORT).unwrap().1, Target::Multicast);
    }

    #[test]
    fn a_plain_resolver_gets_its_question_back_and_a_short_lifetime() {
        let (wire, target) = ask(&query(0xABCD, &[(&ours(), TYPE_A, CLASS_IN)]), 54321).unwrap();
        assert_eq!(target, Target::Unicast);
        let mut expected = std::vec![0xAB, 0xCD, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 0];
        expected.extend(wire_name(&ours()));
        expected.extend([0, 1, 0, 1]);
        expected.extend([0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 10, 0, 4, 192, 168, 1, 42]);
        assert_eq!(wire, expected);
        // Asked for an IPv6 address, it says there is none.
        let v6 = query(0xABCD, &[(&ours(), TYPE_AAAA, CLASS_IN)]);
        let (wire, target) = ask(&v6, 54321).unwrap();
        assert_eq!(target, Target::Unicast);
        let mut expected = v6;
        expected[2] = 0x84;
        assert_eq!(wire, expected);
    }

    #[test]
    fn follows_a_compressed_name() {
        let mut packet = query(0, &[(&["printer", "local"], TYPE_A, CLASS_IN)]);
        packet[5] = 2;
        let suffix = HEADER + 1 + "printer".len();
        packet.push(NAME.len() as u8);
        packet.extend_from_slice(NAME.as_bytes());
        packet.extend([0xC0, suffix as u8, 0, 1, 0, 1]);
        assert!(ask(&packet, PORT).is_some());
        // The end of a compressed name is after its pointer.
        packet.truncate(packet.len() - 1);
        assert_eq!(ask(&packet, PORT), None);
    }

    #[test]
    fn stays_quiet_about_everything_else() {
        for labels in [
            &["printer", "local"][..],
            &["www", NAME, "local"],
            &[NAME],
            &[NAME, "local", "lan"],
            &["calendula-de110a", "local"],
        ] {
            assert_eq!(ask(&query(0, &[(labels, TYPE_A, CLASS_IN)]), PORT), None);
        }
        // Another record type, another class, and a response.
        assert_eq!(ask(&query(0, &[(&ours(), 16, CLASS_IN)]), PORT), None);
        assert_eq!(ask(&query(0, &[(&ours(), TYPE_A, 3)]), PORT), None);
        let mut response = query(0, &[(&ours(), TYPE_A, CLASS_IN)]);
        response[2] = 0x84;
        assert_eq!(ask(&response, PORT), None);
        assert_eq!(ask(&query(0, &[]), PORT), None);
    }

    #[test]
    fn a_hostile_packet_is_ignored() {
        let mut out = [0u8; MAX_REPLY];
        let whole = query(0, &[(&ours(), TYPE_A, CLASS_IN)]);
        let announced = encode_announcement(NAME, [9; 4], &mut out).unwrap();
        let claim = out[..announced].to_vec();
        for cut in 0..whole.len() {
            assert_eq!(ask(&whole[..cut], PORT), None, "cut at {cut}");
        }
        // A claim cut before the end of its address is not a rival.
        let address_end = HEADER + wire_name(&ours()).len() + 14;
        for cut in 0..address_end {
            assert!(!names_a_rival(&claim[..cut], NAME, IP), "cut at {cut}");
        }
        for (first, second) in [(0xC0, 12), (0xC0, 13), (0xFF, 0xFF), (0x40, 1), (63, 1)] {
            let mut packet = std::vec![0u8; HEADER];
            packet[5] = 1;
            packet.extend([first, second, 0, 1, 0, 1]);
            assert_eq!(ask(&packet, PORT), None);
            packet[2] = 0x84;
            assert!(!names_a_rival(&packet, NAME, IP));
        }
        // More questions and records promised than there are bytes.
        let mut greedy = whole.clone();
        greedy[4..12].fill(0xFF);
        assert_eq!(ask(&greedy, PORT), None);
        greedy[2] = 0x84;
        assert!(!names_a_rival(&greedy, NAME, IP));
    }

    #[test]
    fn a_probe_finds_the_reader_already_using_the_name() {
        let mut probe = [0u8; MAX_REPLY];
        let len = encode_probe(NAME, IP, &mut probe).unwrap();
        let mut expected = query(0, &[(&ours(), TYPE_ANY, QU)]);
        expected[9] = 1;
        expected.extend([0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 120, 0, 4, 192, 168, 1, 42]);
        assert_eq!(&probe[..len], expected);
        // The reader holding the name answers the probe, and that answer
        // reads as a rival from any other address.
        let (answer, target) = ask(&probe[..len], PORT).unwrap();
        assert_eq!(target, Target::Unicast);
        assert!(names_a_rival(&answer, NAME, [192, 168, 1, 43]));
        assert!(!names_a_rival(&answer, NAME, IP), "our own record");
        assert!(!names_a_rival(&answer, "calendula-de110a", [1; 4]));
        // Our own probe, heard back, is not a claim. Nor is an ordinary
        // question from somebody looking for the reader.
        assert!(!names_a_rival(&probe[..len], NAME, IP));
        let question = query(0, &[(&ours(), TYPE_A, CLASS_IN)]);
        assert!(!names_a_rival(&question, NAME, IP));
    }

    #[test]
    fn a_name_held_with_any_kind_of_record_is_taken() {
        let response = |kind: u16, data: &[u8]| {
            let mut packet = std::vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
            packet.extend(wire_name(&ours()));
            packet.extend(kind.to_be_bytes());
            packet.extend([0x80, 1, 0, 0, 0, 120, 0, data.len() as u8]);
            packet.extend(data);
            packet
        };
        let cname = response(5, &wire_name(&["other", "local"]));
        assert!(names_a_rival(&cname, NAME, IP));
        assert!(names_a_rival(&response(TYPE_AAAA, &[0xFE; 16]), NAME, IP));
        assert!(!names_a_rival(&cname, "calendula-de110a", IP));
        // The same record in another class is about something else.
        let mut chaos = cname.clone();
        let class = HEADER + wire_name(&ours()).len() + 2;
        chaos[class..class + 2].copy_from_slice(&[0, 3]);
        assert!(!names_a_rival(&chaos, NAME, IP));
        // A device letting the name go does not hold it.
        for held in [&cname, &response(TYPE_A, &[192, 168, 1, 43])] {
            assert!(names_a_rival(held, NAME, IP));
            let mut withdrawn = held.clone();
            withdrawn[class + 2..class + 6].fill(0);
            assert!(!names_a_rival(&withdrawn, NAME, IP));
        }
        // The two records this reader sends, heard back.
        let nsec = [0xC0, 12, 0, 1, 0x40];
        assert!(!names_a_rival(&response(TYPE_NSEC, &nsec), NAME, IP));
        assert!(!names_a_rival(&response(TYPE_A, &IP), NAME, IP));
    }

    /// Neither of two readers starting together has the name yet, so neither
    /// answers the other. Exactly one of them has to give way.
    #[test]
    fn two_readers_asking_at_once_agree_on_who_gives_way() {
        let probe = |ip| {
            let mut out = [0u8; MAX_REPLY];
            let len = encode_probe(NAME, ip, &mut out).unwrap();
            out[..len].to_vec()
        };
        for (low, high) in [
            ([192, 168, 1, 42], [192, 168, 1, 43]),
            ([192, 168, 1, 99], [192, 168, 1, 200]),
            ([10, 0, 0, 255], [10, 0, 1, 0]),
        ] {
            assert!(names_a_rival(&probe(high), NAME, low));
            assert!(!names_a_rival(&probe(low), NAME, high));
            assert!(!names_a_rival(&probe(high), "calendula-de110a", low));
        }
        // A cut probe settles nothing.
        let whole = probe([192, 168, 1, 43]);
        for cut in 0..whole.len() {
            assert!(!names_a_rival(&whole[..cut], NAME, IP), "cut at {cut}");
        }
    }

    /// A rival with more than an IPv4 address is compared by its first record
    /// in the standard's order, whichever came first in the packet.
    #[test]
    fn a_rivals_records_are_compared_in_order() {
        let probe = |first_v6: bool, last: u8| {
            let mut packet = query(0, &[(&ours(), TYPE_ANY, QU)]);
            packet[9] = 2;
            let mut v4 = std::vec![0xC0, 12, 0, 1, 0, 1, 0, 0, 0, 120, 0, 4];
            v4.extend([192, 168, 1, last]);
            let mut v6 = std::vec![0xC0, 12, 0, 28, 0, 1, 0, 0, 0, 120, 0, 16];
            v6.extend([0xFE; 16]);
            let records = if first_v6 { [v6, v4] } else { [v4, v6] };
            packet.extend(records.concat());
            packet
        };
        for first_v6 in [true, false] {
            assert!(names_a_rival(&probe(first_v6, 43), NAME, IP));
            assert!(!names_a_rival(&probe(first_v6, 41), NAME, IP));
        }
    }

    #[test]
    fn a_reply_that_does_not_fit_is_not_sent() {
        let whole = query(0, &[(&ours(), TYPE_A, CLASS_IN)]);
        for room in 0..60 {
            let mut out = std::vec![0u8; room];
            if let Some(reply) = handle_query(&whole, PORT, NAME, IP, &mut out) {
                assert!(reply.len <= room);
            }
        }
        let longest = "a".repeat(MAX_LABEL);
        let mut out = [0u8; MAX_REPLY];
        assert!(encode_announcement(&longest, IP, &mut out).is_some());
        assert!(encode_announcement(&(longest + "a"), IP, &mut out).is_none());
    }
}
