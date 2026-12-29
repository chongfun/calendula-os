//! Captive-portal protocol pieces for the onboarding hotspot.
//!
//! Sans-IO: a minimal DHCP server codec (enough to lease
//! addresses to a phone), a DNS catch-all responder (every name resolves
//! to the portal), and HTTP request parsing for the credential form. The
//! firmware's wifi task owns the sockets; host tests drive everything
//! here with byte slices.

// ------------------------------------------------------------------
// DHCP server
// ------------------------------------------------------------------

const DHCP_MAGIC: [u8; 4] = [0x63, 0x82, 0x53, 0x63];
const BOOTREQUEST: u8 = 1;
const BOOTREPLY: u8 = 2;
const DHCP_DISCOVER: u8 = 1;
const DHCP_OFFER: u8 = 2;
const DHCP_REQUEST: u8 = 3;
const DHCP_ACK: u8 = 5;
const DHCP_NAK: u8 = 6;
/// Fixed-field DHCP frame length before the options area.
const DHCP_OPTIONS_AT: usize = 240;
pub const DHCP_REPLY_LEN: usize = 300;
const LEASE_SECS: u32 = 3600;
const OFFER_HOLD_SECS: u32 = 60;
const MAX_LEASES: usize = 4;

/// A DHCP lease confirmed by [`DhcpServer::handle_reply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhcpLease {
    pub ip: [u8; 4],
    /// True until [`DhcpServer::confirm_lease`] runs for a newly assigned or
    /// reassigned slot, so callers can drop any prior client state for `ip`.
    pub fresh: bool,
    slot: u8,
}

/// Encoded DHCP reply length plus any confirmed lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhcpReply {
    pub len: usize,
    pub granted: Option<DhcpLease>,
}

/// Hands out addresses from `portal_ip+1` upward on a /24. The pool is
/// tiny because onboarding serves one phone (tolerating a second device
/// wandering in), and each slot tracks its expiry so active leases are never
/// recycled out from under a connected client.
pub struct DhcpServer {
    portal_ip: [u8; 4],
    leases: [Option<[u8; 6]>; MAX_LEASES],
    expires_at: [u64; MAX_LEASES],
    fresh_lease: [bool; MAX_LEASES],
}

impl DhcpServer {
    pub const fn new(portal_ip: [u8; 4]) -> Self {
        Self {
            portal_ip,
            leases: [None; MAX_LEASES],
            expires_at: [0; MAX_LEASES],
            fresh_lease: [false; MAX_LEASES],
        }
    }

    fn lease_ip(&self, slot: usize) -> [u8; 4] {
        let mut ip = self.portal_ip;
        ip[3] = ip[3].wrapping_add(1 + slot as u8);
        ip
    }

    fn is_claimable(&self, slot: usize, now_secs: u64) -> bool {
        self.leases[slot].is_none() || now_secs >= self.expires_at[slot]
    }

    fn pick_claimable_slot(&self, now_secs: u64) -> Option<usize> {
        if let Some(slot) = self.leases.iter().position(|lease| lease.is_none()) {
            return Some(slot);
        }
        (0..MAX_LEASES)
            .filter(|&slot| now_secs >= self.expires_at[slot])
            .min_by_key(|&slot| (self.expires_at[slot], slot))
    }

    fn claim_slot(&mut self, slot: usize, mac: [u8; 6], expires_at: u64) {
        self.leases[slot] = Some(mac);
        self.expires_at[slot] = expires_at;
        self.fresh_lease[slot] = true;
    }

    /// Mark `lease` as no longer fresh after its ACK has been sent and any
    /// per-address state from a prior occupant has been invalidated.
    pub fn confirm_lease(&mut self, lease: DhcpLease) {
        if let Some(flag) = self.fresh_lease.get_mut(usize::from(lease.slot)) {
            *flag = false;
        }
    }

    /// Whether `reply`, encoded by [`Self::handle`], gives a device its
    /// address for good: it has joined.
    pub fn grants_lease(reply: &[u8]) -> bool {
        option_value(reply.get(DHCP_OPTIONS_AT..).unwrap_or(&[]), 53) == Some(&[DHCP_ACK])
    }

    /// Handles one received UDP payload from port 67. Returns the reply
    /// length when the packet warrants a broadcast reply from `out`.
    pub fn handle(&mut self, request: &[u8], out: &mut [u8]) -> Option<usize> {
        self.handle_reply(request, 0, out).map(|reply| reply.len)
    }

    /// Handles one received UDP payload from port 67 using monotonic seconds
    /// `now_secs`, returning both the reply length and any ACKed lease metadata.
    pub fn handle_reply(
        &mut self,
        request: &[u8],
        now_secs: u64,
        out: &mut [u8],
    ) -> Option<DhcpReply> {
        if request.len() < DHCP_OPTIONS_AT
            || request[0] != BOOTREQUEST
            || request[236..240] != DHCP_MAGIC
            || out.len() < DHCP_REPLY_LEN
        {
            return None;
        }
        let message_type = option_value(&request[DHCP_OPTIONS_AT..], 53)?
            .first()
            .copied()?;
        if !matches!(message_type, DHCP_DISCOVER | DHCP_REQUEST) {
            return None;
        }
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&request[28..34]);
        let existing = self.leases.iter().position(|lease| *lease == Some(mac));

        let (reply_type, slot) = match message_type {
            DHCP_DISCOVER => {
                let hold_until = now_secs.saturating_add(u64::from(OFFER_HOLD_SECS));
                if let Some(slot) = existing {
                    // Do not shorten an active lease if a client re-discovers.
                    self.expires_at[slot] = self.expires_at[slot].max(hold_until);
                    (DHCP_OFFER, Some(slot))
                } else {
                    let slot = self.pick_claimable_slot(now_secs)?;
                    self.claim_slot(slot, mac, hold_until);
                    (DHCP_OFFER, Some(slot))
                }
            }
            DHCP_REQUEST => {
                let requested = requested_ip(request);
                let lease_until = now_secs.saturating_add(u64::from(LEASE_SECS));
                if let Some(slot) = existing {
                    // A client requesting an address we did not offer gets a
                    // NAK so it restarts discovery against this server.
                    if requested == Some(self.lease_ip(slot)) {
                        self.expires_at[slot] = lease_until;
                        (DHCP_ACK, Some(slot))
                    } else {
                        (DHCP_NAK, None)
                    }
                } else if let Some(slot) = requested.and_then(|ip| {
                    (0..MAX_LEASES).find(|&slot| {
                        self.is_claimable(slot, now_secs) && self.lease_ip(slot) == ip
                    })
                }) {
                    self.claim_slot(slot, mac, lease_until);
                    (DHCP_ACK, Some(slot))
                } else if self.pick_claimable_slot(now_secs).is_some() {
                    (DHCP_NAK, None)
                } else {
                    // Pool exhausted by active leases: stay silent rather than
                    // reclaiming an address still in use.
                    return None;
                }
            }
            _ => unreachable!(),
        };

        out[..DHCP_REPLY_LEN].fill(0);
        out[0] = BOOTREPLY;
        out[1] = request[1]; // htype
        out[2] = request[2]; // hlen
        out[4..8].copy_from_slice(&request[4..8]); // xid
        out[10..12].copy_from_slice(&request[10..12]); // flags
        if let Some(slot) = slot {
            let your_ip = self.lease_ip(slot);
            out[16..20].copy_from_slice(&your_ip); // yiaddr
            out[20..24].copy_from_slice(&self.portal_ip); // siaddr
        }
        out[28..44].copy_from_slice(&request[28..44]); // chaddr
        out[236..240].copy_from_slice(&DHCP_MAGIC);

        let mut at = DHCP_OPTIONS_AT;
        let mut push = |bytes: &[u8]| {
            out[at..at + bytes.len()].copy_from_slice(bytes);
            at += bytes.len();
        };
        push(&[53, 1, reply_type]);
        push(&[54, 4]);
        push(&self.portal_ip); // server identifier
        if reply_type != DHCP_NAK {
            push(&[51, 4]);
            push(&LEASE_SECS.to_be_bytes());
            push(&[1, 4, 255, 255, 255, 0]); // subnet mask
            push(&[3, 4]);
            push(&self.portal_ip); // router
            push(&[6, 4]);
            push(&self.portal_ip); // dns -> the captive responder
        }
        push(&[255]);
        let granted = (reply_type == DHCP_ACK)
            .then_some(slot)
            .flatten()
            .map(|slot| DhcpLease {
                ip: self.lease_ip(slot),
                fresh: self.fresh_lease[slot],
                slot: slot as u8,
            });
        Some(DhcpReply {
            len: DHCP_REPLY_LEN,
            granted,
        })
    }
}

fn requested_ip(request: &[u8]) -> Option<[u8; 4]> {
    match option_value(&request[DHCP_OPTIONS_AT..], 50) {
        Some(value) => value.get(..4).and_then(|ip| ip.try_into().ok()),
        // No option 50: renewing via ciaddr when non-zero.
        None => {
            let ciaddr: [u8; 4] = request[12..16].try_into().ok()?;
            (ciaddr != [0, 0, 0, 0]).then_some(ciaddr)
        }
    }
}

fn option_value(options: &[u8], wanted: u8) -> Option<&[u8]> {
    let mut at = 0;
    while at < options.len() {
        let code = options[at];
        match code {
            0 => at += 1,
            255 => return None,
            _ => {
                let len = *options.get(at + 1)? as usize;
                let value = options.get(at + 2..at + 2 + len)?;
                if code == wanted {
                    return Some(value);
                }
                at += 2 + len;
            }
        }
    }
    None
}

// ------------------------------------------------------------------
// DNS catch-all
// ------------------------------------------------------------------

/// Answers every single-question query so resolvers never stall: A and
/// ANY get the portal address, every other type (phones fire AAAA and
/// HTTPS alongside A) gets an immediate empty NOERROR. Silence here is
/// what breaks captive-portal detection — the probe waits out a DNS
/// timeout and the phone never raises its sign-in sheet.
pub fn dns_answer(query: &[u8], portal_ip: [u8; 4], out: &mut [u8]) -> Option<usize> {
    if query.len() < 12 || query[2] & 0x80 != 0 {
        return None; // not a query
    }
    let qdcount = u16::from_be_bytes([query[4], query[5]]);
    if qdcount != 1 {
        return None;
    }
    // Walk the QNAME labels.
    let mut at = 12;
    loop {
        let len = *query.get(at)? as usize;
        if len == 0 {
            at += 1;
            break;
        }
        if len & 0xC0 != 0 {
            return None; // compression in a question is nonsense
        }
        at += 1 + len;
    }
    let qtype = u16::from_be_bytes([*query.get(at)?, *query.get(at + 1)?]);
    let question_end = at + 4;
    // The question is copied whole, so the two QCLASS bytes have to be there
    // too: a datagram cut short after QTYPE is not a question to answer.
    let question = query.get(..question_end)?;
    let answers = if qtype == 1 || qtype == 255 {
        1u16
    } else {
        0u16
    };

    let answer_len = question_end + usize::from(answers) * 16;
    if out.len() < answer_len {
        return None;
    }
    out[..question_end].copy_from_slice(question);
    out[2] = 0x84; // response, authoritative
    out[3] = 0x00;
    out[6..8].copy_from_slice(&answers.to_be_bytes());
    out[8..12].fill(0);
    if answers == 1 {
        let answer = &mut out[question_end..answer_len];
        answer[0] = 0xC0; // pointer to the question name
        answer[1] = 0x0C;
        answer[2..4].copy_from_slice(&1u16.to_be_bytes()); // type A
        answer[4..6].copy_from_slice(&1u16.to_be_bytes()); // class IN
        answer[6..10].copy_from_slice(&60u32.to_be_bytes()); // ttl
        answer[10..12].copy_from_slice(&4u16.to_be_bytes());
        answer[12..16].copy_from_slice(&portal_ip);
    }
    Some(answer_len)
}

// ------------------------------------------------------------------
// HTTP request side
// ------------------------------------------------------------------

/// What Apple's devices expect of a network that reaches the internet.
pub const APPLE_ONLINE_PAGE: &str =
    "<HTML><HEAD><TITLE>Success</TITLE></HEAD><BODY>Success</BODY></HTML>";

/// How the book hotspot answers a request that does not carry the session's
/// shelf token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInResponse {
    /// Answer with [`APPLE_ONLINE_PAGE`]: this client's sheet has already
    /// received the reader's note.
    Online,
    /// Answer with the reader's note. Does not advance this client's
    /// Apple sign-in check on its own.
    Note,
    /// Answer with the reader's note for this client's Apple sign-in sheet.
    /// The `u16` generation guards against marking a reassigned address after
    /// an earlier occupant's response finishes. Call
    /// [`SignInCheck::record_note_delivered`] only after writing and flushing
    /// the response succeed with an empty send queue.
    SheetNote(u16),
}

#[derive(Clone, Copy)]
struct ClientSignIn {
    peer: [u8; 4],
    generation: u16,
    note_shown: bool,
}

/// Answers a phone's check for a sign-in page on the book hotspot. An iPhone
/// leaves the network if the sheet closes before the check succeeds, so the
/// check passes once that phone's sheet has received the reader's note.
pub struct SignInCheck {
    clients: [Option<ClientSignIn>; MAX_LEASES],
    next_evict: u8,
    next_generation: u16,
}

impl Default for SignInCheck {
    fn default() -> Self {
        Self::new()
    }
}

impl SignInCheck {
    pub const fn new() -> Self {
        Self {
            clients: [None; MAX_LEASES],
            next_evict: 0,
            next_generation: 1,
        }
    }

    /// Classify how to answer this tokenless request for `peer`. `head` is the
    /// raw request line and headers. Does not record sheet delivery; call
    /// [`Self::record_note_delivered`] after writing and flushing succeed with
    /// an empty send queue.
    pub fn classify(&mut self, peer: [u8; 4], head: &[u8]) -> SignInResponse {
        if is_apple_probe_check(head) {
            let client = self.slot_for(peer);
            return if client.note_shown {
                SignInResponse::Online
            } else {
                SignInResponse::Note
            };
        }
        if is_apple_captive_request(head) {
            if let Some(client) = self.find(peer).filter(|client| !client.note_shown) {
                return SignInResponse::SheetNote(client.generation);
            }
        }
        SignInResponse::Note
    }

    /// Record that `peer`'s sign-in sheet actually received the reader's note,
    /// provided its slot still matches `generation`.
    pub fn record_note_delivered(&mut self, peer: [u8; 4], generation: u16) {
        if let Some(client) = self.find_mut(peer) {
            if client.generation == generation {
                client.note_shown = true;
            }
        }
    }

    /// Clear any sign-in history held for `peer` when DHCP assigns or
    /// reassigns that address to a new device.
    pub fn reset_peer(&mut self, peer: [u8; 4]) {
        for slot in &mut self.clients {
            if slot.is_some_and(|client| client.peer == peer) {
                *slot = None;
            }
        }
    }

    fn find(&self, peer: [u8; 4]) -> Option<&ClientSignIn> {
        self.clients
            .iter()
            .filter_map(|slot| slot.as_ref())
            .find(|client| client.peer == peer)
    }

    fn find_mut(&mut self, peer: [u8; 4]) -> Option<&mut ClientSignIn> {
        self.clients
            .iter_mut()
            .filter_map(|slot| slot.as_mut())
            .find(|client| client.peer == peer)
    }

    fn slot_for(&mut self, peer: [u8; 4]) -> &mut ClientSignIn {
        if let Some(index) = self
            .clients
            .iter()
            .position(|slot| slot.is_some_and(|client| client.peer == peer))
        {
            return self.clients[index]
                .as_mut()
                .expect("matched sign-in slot is occupied");
        }
        let index = self
            .clients
            .iter()
            .position(Option::is_none)
            .unwrap_or_else(|| {
                let evicted = usize::from(self.next_evict) % MAX_LEASES;
                self.next_evict = self.next_evict.wrapping_add(1) % (MAX_LEASES as u8);
                evicted
            });
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.clients[index].insert(ClientSignIn {
            peer,
            generation,
            note_shown: false,
        })
    }
}

fn is_apple_probe_check(head: &[u8]) -> bool {
    const APPLE_CHECK: &[u8] = b"CaptiveNetworkSupport";
    has_header_matching(head, b"user-agent", |value| {
        value
            .windows(APPLE_CHECK.len())
            .any(|window| window == APPLE_CHECK)
    })
}

fn is_apple_captive_request(head: &[u8]) -> bool {
    if !head.starts_with(b"GET ") {
        return false;
    }
    let is_probe_path = request_line_path(head).is_some_and(|raw_path| {
        let path = raw_path.split(|&b| b == b'?').next().unwrap_or(raw_path);
        path == b"/hotspot-detect.html" || path == b"/library/test/success.html"
    });
    is_probe_path || has_host_header(head, b"captive.apple.com")
}

fn has_host_header(head: &[u8], expected: &[u8]) -> bool {
    has_header_matching(head, b"host", |value| {
        let host = value.strip_suffix(b":80").unwrap_or(value);
        host.eq_ignore_ascii_case(expected)
    })
}

fn has_header_matching(head: &[u8], name: &[u8], matches: impl Fn(&[u8]) -> bool) -> bool {
    head.split(|&b| b == b'\n')
        .skip(1)
        .map(|raw| raw.strip_suffix(b"\r").unwrap_or(raw))
        .take_while(|line| !line.is_empty())
        .any(|line| {
            let Some(colon) = line.iter().position(|&b| b == b':') else {
                return false;
            };
            line[..colon].eq_ignore_ascii_case(name) && matches(line[colon + 1..].trim_ascii())
        })
}

pub struct HttpRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a [u8],
}

/// A request line plus headers, before the body has arrived: what a
/// streaming upload needs. `body_start` indexes into the raw buffer;
/// bytes past it belong to the body.
pub struct HttpRequestHead<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub content_length: usize,
    pub body_start: usize,
}

/// Parses once the header terminator is present; `None` means keep
/// reading.
pub fn parse_request_head(raw: &[u8]) -> Option<HttpRequestHead<'_>> {
    let headers_end = raw.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
    let head = core::str::from_utf8(&raw[..headers_end]).ok()?;
    let mut request_line = head.lines().next()?.split(' ');
    let method = request_line.next()?;
    let path = request_line.next()?;
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    Some(HttpRequestHead {
        method,
        path,
        content_length,
        body_start: headers_end,
    })
}

/// The request's path as soon as the first line is whole, ahead of the
/// headers. It is the path [`parse_request_head`] reports once they are in.
pub fn request_line_path(raw: &[u8]) -> Option<&[u8]> {
    let end = raw.iter().position(|&byte| byte == b'\n')?;
    let line = raw.get(..end)?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    line.split(|&byte| byte == b' ').nth(1)
}

/// Splits a buffered request once the header/body boundary and declared
/// content length are present. `None` means keep reading.
pub fn parse_request(raw: &[u8]) -> Option<HttpRequest<'_>> {
    let headers_end = raw.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
    let head = core::str::from_utf8(&raw[..headers_end]).ok()?;
    let mut request_line = head.lines().next()?.split(' ');
    let method = request_line.next()?;
    let path = request_line.next()?;
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    // A declared length no buffer could hold reads as "not here yet", the
    // same as one the buffer has not caught up with. The caller gives up on
    // either when its buffer fills.
    let body_end = headers_end.checked_add(content_length)?;
    let body = raw.get(headers_end..body_end)?;
    Some(HttpRequest { method, path, body })
}

/// Pulls one key out of a urlencoded form body, decoding `%XX` and `+`
/// into `out`. Returns the decoded value.
pub fn form_value<'a>(body: &[u8], key: &str, out: &'a mut [u8]) -> Option<&'a str> {
    for pair in body.split(|byte| *byte == b'&') {
        let mut halves = pair.splitn(2, |byte| *byte == b'=');
        let name = halves.next()?;
        let value = halves.next().unwrap_or(&[]);
        if name != key.as_bytes() {
            continue;
        }
        let mut written = 0;
        let mut at = 0;
        while at < value.len() {
            if written >= out.len() {
                return None;
            }
            out[written] = match value[at] {
                b'+' => b' ',
                b'%' => {
                    let high = hex_nibble(*value.get(at + 1)?)?;
                    let low = hex_nibble(*value.get(at + 2)?)?;
                    at += 2;
                    (high << 4) | low
                }
                byte => byte,
            };
            written += 1;
            at += 1;
        }
        return core::str::from_utf8(&out[..written]).ok();
    }
    None
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    const PORTAL: [u8; 4] = [192, 168, 4, 1];

    fn dhcp_request(message_type: u8, mac: [u8; 6], extra: &[u8]) -> std::vec::Vec<u8> {
        let mut packet = std::vec![0u8; DHCP_OPTIONS_AT];
        packet[0] = BOOTREQUEST;
        packet[1] = 1;
        packet[2] = 6;
        packet[4..8].copy_from_slice(&0xdeadbeefu32.to_be_bytes());
        packet[28..34].copy_from_slice(&mac);
        packet[236..240].copy_from_slice(&DHCP_MAGIC);
        packet.extend_from_slice(&[53, 1, message_type]);
        packet.extend_from_slice(extra);
        packet.push(255);
        packet
    }

    #[test]
    fn an_iphones_check_passes_only_after_its_sheet_has_the_note() {
        let phone = [192, 168, 4, 2];
        let check = b"GET /hotspot-detect.html HTTP/1.0\r\nUser-Agent: CaptiveNetworkSupport-481 wispr\r\n\r\n";
        let sheet =
            b"GET /hotspot-detect.html HTTP/1.1\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        let mut sign_in = SignInCheck::new();
        assert_eq!(sign_in.classify(phone, check), SignInResponse::Note);
        assert_eq!(
            sign_in.classify(phone, check),
            SignInResponse::Note,
            "asked again before the sheet opens"
        );
        let SignInResponse::SheetNote(generation) = sign_in.classify(phone, sheet) else {
            panic!("expected SheetNote");
        };
        assert_eq!(
            sign_in.classify(phone, check),
            SignInResponse::Note,
            "delivery was not yet recorded"
        );
        assert_eq!(
            sign_in.classify(phone, sheet),
            SignInResponse::SheetNote(generation)
        );
        sign_in.record_note_delivered(phone, generation);
        assert_eq!(sign_in.classify(phone, check), SignInResponse::Online);
        assert_eq!(
            sign_in.classify(phone, sheet),
            SignInResponse::Note,
            "the note stays readable"
        );
    }

    #[test]
    fn sign_in_checks_are_isolated_per_client_and_evict_round_robin() {
        let check = b"GET /hotspot-detect.html HTTP/1.0\r\nUser-Agent: CaptiveNetworkSupport-481 wispr\r\n\r\n";
        let sheet =
            b"GET /hotspot-detect.html HTTP/1.1\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        let bg = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let phone_a = [192, 168, 4, 2];
        let phone_b = [192, 168, 4, 3];

        let mut sign_in = SignInCheck::new();
        assert_eq!(sign_in.classify(phone_a, check), SignInResponse::Note);
        let SignInResponse::SheetNote(gen_a) = sign_in.classify(phone_a, sheet) else {
            panic!("expected SheetNote for phone A");
        };
        sign_in.record_note_delivered(phone_a, gen_a);
        assert_eq!(sign_in.classify(phone_a, check), SignInResponse::Online);

        // Phone B has not received the instructions yet.
        assert_eq!(sign_in.classify(phone_b, check), SignInResponse::Note);
        let SignInResponse::SheetNote(gen_b) = sign_in.classify(phone_b, sheet) else {
            panic!("expected SheetNote for phone B");
        };
        assert_eq!(sign_in.classify(phone_b, check), SignInResponse::Note);
        assert_eq!(sign_in.classify(phone_a, check), SignInResponse::Online);
        sign_in.record_note_delivered(phone_b, gen_b);
        assert_eq!(sign_in.classify(phone_b, check), SignInResponse::Online);

        // Background HTTP from unrelated addresses must not evict probed phones.
        for octet in 10..20 {
            assert_eq!(
                sign_in.classify([192, 168, 4, octet], bg),
                SignInResponse::Note
            );
        }
        assert_eq!(sign_in.classify(phone_a, check), SignInResponse::Online);
        assert_eq!(sign_in.classify(phone_b, check), SignInResponse::Online);

        // Fill remaining slots and verify the next probed client evicts slot 0.
        let phone_c = [192, 168, 4, 4];
        let phone_d = [192, 168, 4, 5];
        let phone_e = [192, 168, 4, 6];
        assert_eq!(sign_in.classify(phone_c, check), SignInResponse::Note);
        assert_eq!(sign_in.classify(phone_d, check), SignInResponse::Note);
        assert_eq!(sign_in.classify(phone_e, check), SignInResponse::Note);
        assert_eq!(sign_in.classify(phone_b, check), SignInResponse::Online);
        assert_eq!(sign_in.classify(phone_a, check), SignInResponse::Note);
    }

    #[test]
    fn reassigning_a_dhcp_address_invalidates_prior_sign_in_history() {
        let check = b"GET /hotspot-detect.html HTTP/1.0\r\nUser-Agent: CaptiveNetworkSupport-481 wispr\r\n\r\n";
        let sheet =
            b"GET /hotspot-detect.html HTTP/1.1\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        let mut dhcp = DhcpServer::new(PORTAL);
        let mut out = [0u8; DHCP_REPLY_LEN];
        let mut sign_in = SignInCheck::new();

        // Fill all four lease slots at t = 0.
        for slot in 0..MAX_LEASES {
            let mac = [2, 0, 0, 0, 0, slot as u8 + 1];
            let req = dhcp_request(DHCP_REQUEST, mac, &[50, 4, 192, 168, 4, (slot + 2) as u8]);
            let reply = dhcp.handle_reply(&req, 0, &mut out).unwrap();
            let lease = reply.granted.unwrap();
            assert!(lease.fresh);
            dhcp.confirm_lease(lease);
        }

        // First device completes its captive sheet and remembers Online.
        let recycled_ip = [192, 168, 4, 2];
        assert_eq!(sign_in.classify(recycled_ip, check), SignInResponse::Note);
        let SignInResponse::SheetNote(old_gen) = sign_in.classify(recycled_ip, sheet) else {
            panic!("expected SheetNote for first occupant");
        };
        sign_in.record_note_delivered(recycled_ip, old_gen);
        assert_eq!(sign_in.classify(recycled_ip, check), SignInResponse::Online);

        // Before the leases expire, a fifth MAC cannot evict an active occupant.
        let fifth_mac = [2, 0, 0, 0, 0, 9];
        let discover5 = dhcp_request(DHCP_DISCOVER, fifth_mac, &[]);
        let req5 = dhcp_request(DHCP_REQUEST, fifth_mac, &[50, 4, 192, 168, 4, 2]);
        let req5_foreign = dhcp_request(DHCP_REQUEST, fifth_mac, &[50, 4, 10, 0, 0, 5]);
        let almost_expired = u64::from(LEASE_SECS) - 1;
        assert!(dhcp
            .handle_reply(&discover5, almost_expired, &mut out)
            .is_none());
        assert!(dhcp.handle_reply(&req5, almost_expired, &mut out).is_none());
        assert!(dhcp
            .handle_reply(&req5_foreign, almost_expired, &mut out)
            .is_none());
        assert_eq!(sign_in.classify(recycled_ip, check), SignInResponse::Online);

        // Once the leases expire, the fifth MAC claims 192.168.4.2 and clears prior history.
        let expired_at = u64::from(LEASE_SECS);
        let lease5 = dhcp
            .handle_reply(&req5, expired_at, &mut out)
            .unwrap()
            .granted
            .unwrap();
        assert_eq!(lease5.ip, recycled_ip);
        assert!(lease5.fresh);
        dhcp.confirm_lease(lease5);
        sign_in.reset_peer(lease5.ip);
        assert_eq!(sign_in.classify(recycled_ip, check), SignInResponse::Note);

        // A stale delivery token from the prior occupant cannot mark the new one.
        sign_in.record_note_delivered(recycled_ip, old_gen);
        assert_eq!(sign_in.classify(recycled_ip, check), SignInResponse::Note);

        // The new device completes its sheet; renewing the same MAC stays Online.
        let SignInResponse::SheetNote(new_gen) = sign_in.classify(recycled_ip, sheet) else {
            panic!("expected SheetNote for fifth device");
        };
        assert_ne!(new_gen, old_gen);
        sign_in.record_note_delivered(recycled_ip, new_gen);
        assert_eq!(sign_in.classify(recycled_ip, check), SignInResponse::Online);

        let renew5 = dhcp
            .handle_reply(&req5, expired_at + 10, &mut out)
            .unwrap()
            .granted
            .unwrap();
        assert!(!renew5.fresh);
        assert_eq!(sign_in.classify(recycled_ip, check), SignInResponse::Online);
    }

    #[test]
    fn dhcp_protects_renewed_leases_and_reclaims_expired_offers_and_slots() {
        let mut dhcp = DhcpServer::new(PORTAL);
        let mut out = [0u8; DHCP_REPLY_LEN];

        // A NAK for a foreign IP must not consume a pool slot.
        let foreign = dhcp_request(DHCP_REQUEST, [2, 0, 0, 0, 0, 99], &[50, 4, 10, 0, 0, 5]);
        let nak = dhcp.handle_reply(&foreign, 0, &mut out).unwrap();
        assert_eq!(nak.granted, None);
        assert_eq!(
            option_value(&out[DHCP_OPTIONS_AT..nak.len], 53),
            Some(&[DHCP_NAK][..])
        );

        // Fill slots 0..3 with confirmed leases at t = 0, except slot 3 which
        // holds an unconfirmed DISCOVER offer.
        for slot in 0..MAX_LEASES - 1 {
            let mac = [2, 0, 0, 0, 0, slot as u8 + 1];
            let req = dhcp_request(DHCP_REQUEST, mac, &[50, 4, 192, 168, 4, (slot + 2) as u8]);
            let lease = dhcp
                .handle_reply(&req, 0, &mut out)
                .unwrap()
                .granted
                .unwrap();
            assert_eq!(lease.ip, [192, 168, 4, (slot + 2) as u8]);
            dhcp.confirm_lease(lease);
        }
        let offer_mac = [2, 0, 0, 0, 0, 4];
        let offer_req = dhcp_request(DHCP_DISCOVER, offer_mac, &[]);
        let offer = dhcp.handle_reply(&offer_req, 0, &mut out).unwrap();
        assert_eq!(offer.granted, None);
        assert_eq!(&out[16..20], &[192, 168, 4, 5]);

        // Before OFFER_HOLD_SECS the unconfirmed offer keeps slot 3 reserved.
        let mac5 = [2, 0, 0, 0, 0, 5];
        let discover5 = dhcp_request(DHCP_DISCOVER, mac5, &[]);
        assert!(dhcp
            .handle_reply(&discover5, u64::from(OFFER_HOLD_SECS) - 1, &mut out)
            .is_none());

        // At OFFER_HOLD_SECS the abandoned offer can be reclaimed and confirmed.
        let reclaim_offer = dhcp
            .handle_reply(&discover5, u64::from(OFFER_HOLD_SECS), &mut out)
            .unwrap();
        assert_eq!(reclaim_offer.granted, None);
        assert_eq!(&out[16..20], &[192, 168, 4, 5]);
        let req5 = dhcp_request(DHCP_REQUEST, mac5, &[50, 4, 192, 168, 4, 5]);
        let lease5 = dhcp
            .handle_reply(&req5, u64::from(OFFER_HOLD_SECS), &mut out)
            .unwrap()
            .granted
            .unwrap();
        assert_eq!(lease5.ip, [192, 168, 4, 5]);
        assert!(lease5.fresh);
        dhcp.confirm_lease(lease5);

        // Renew slot 0 before LEASE_SECS and verify a re-DISCOVER cannot shorten it.
        let mac1 = [2, 0, 0, 0, 0, 1];
        let renew1 = dhcp_request(DHCP_REQUEST, mac1, &[50, 4, 192, 168, 4, 2]);
        let renewed = dhcp
            .handle_reply(&renew1, 1000, &mut out)
            .unwrap()
            .granted
            .unwrap();
        assert!(!renewed.fresh);
        let rediscover1 = dhcp_request(DHCP_DISCOVER, mac1, &[]);
        assert!(dhcp.handle_reply(&rediscover1, 1000, &mut out).is_some());

        // At t = LEASE_SECS, slot 0 is still active; slot 1 (192.168.4.3) is the
        // earliest expired slot and is reclaimed instead.
        let mac6 = [2, 0, 0, 0, 0, 6];
        let discover6 = dhcp_request(DHCP_DISCOVER, mac6, &[]);
        assert!(dhcp
            .handle_reply(&discover6, u64::from(LEASE_SECS), &mut out)
            .is_some());
        assert_eq!(&out[16..20], &[192, 168, 4, 3]);
    }

    #[test]
    fn background_http_traffic_does_not_pass_the_iphone_check() {
        let phone = [192, 168, 4, 2];
        let check = b"GET /hotspot-detect.html HTTP/1.0\r\nUser-Agent: CaptiveNetworkSupport-481 wispr\r\n\r\n";
        let example = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let ocsp = b"GET / HTTP/1.1\r\nHost: ocsp.apple.com\r\n\r\n";
        let android = b"GET /generate_204 HTTP/1.1\r\nHost: connectivitycheck.gstatic.com\r\n\r\n";
        let early_sheet =
            b"GET /hotspot-detect.html HTTP/1.1\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        let legacy_sheet =
            b"GET /library/test/success.html HTTP/1.1\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        let host_sheet =
            b"GET / HTTP/1.1\r\nHost: Captive.Apple.Com\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";

        let mut sign_in = SignInCheck::new();
        let referer_spoof =
            b"GET / HTTP/1.1\r\nHost: example.com\r\nReferer: http://captive.apple.com/\r\n\r\n";
        let suffix_host = b"GET / HTTP/1.1\r\nHost: notcaptive.apple.com\r\n\r\n";
        let post_probe = b"POST /hotspot-detect.html HTTP/1.1\r\nHost: captive.apple.com\r\n\r\n";
        let backup_path = b"GET /hotspot-detect.html.bak HTTP/1.1\r\nHost: example.com\r\n\r\n";
        let non_ua_probe =
            b"GET / HTTP/1.1\r\nHost: example.com\r\nX-Note: CaptiveNetworkSupport\r\n\r\n";
        let query_sheet =
            b"GET /hotspot-detect.html?foo=1 HTTP/1.1\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        let host_port_sheet = b"GET / HTTP/1.1\r\nHost: captive.apple.com:80\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        for req in [example.as_slice(), ocsp, android, non_ua_probe, early_sheet] {
            assert_eq!(sign_in.classify(phone, req), SignInResponse::Note);
        }
        assert!(
            sign_in.find(phone).is_none(),
            "non-User-Agent header must not register a probed client slot"
        );
        assert_eq!(sign_in.classify(phone, check), SignInResponse::Note);
        for req in [
            example.as_slice(),
            ocsp,
            android,
            referer_spoof,
            suffix_host,
            post_probe,
            backup_path,
            non_ua_probe,
        ] {
            assert_eq!(sign_in.classify(phone, req), SignInResponse::Note);
            assert_eq!(sign_in.classify(phone, check), SignInResponse::Note);
        }
        let SignInResponse::SheetNote(legacy_gen) = sign_in.classify(phone, legacy_sheet) else {
            panic!("expected SheetNote for legacy path");
        };
        sign_in.record_note_delivered(phone, legacy_gen);
        assert_eq!(sign_in.classify(phone, check), SignInResponse::Online);

        let mut by_query = SignInCheck::new();
        assert_eq!(by_query.classify(phone, check), SignInResponse::Note);
        let SignInResponse::SheetNote(query_gen) = by_query.classify(phone, query_sheet) else {
            panic!("expected SheetNote for probe path with query string");
        };
        by_query.record_note_delivered(phone, query_gen);
        assert_eq!(by_query.classify(phone, check), SignInResponse::Online);

        let mut by_host = SignInCheck::new();
        assert_eq!(by_host.classify(phone, check), SignInResponse::Note);
        let SignInResponse::SheetNote(host_gen) = by_host.classify(phone, host_sheet) else {
            panic!("expected SheetNote for captive.apple.com host");
        };
        by_host.record_note_delivered(phone, host_gen);
        assert_eq!(by_host.classify(phone, check), SignInResponse::Online);

        let mut by_host_port = SignInCheck::new();
        assert_eq!(by_host_port.classify(phone, check), SignInResponse::Note);
        let SignInResponse::SheetNote(host_port_gen) =
            by_host_port.classify(phone, host_port_sheet)
        else {
            panic!("expected SheetNote for captive.apple.com:80 host");
        };
        by_host_port.record_note_delivered(phone, host_port_gen);
        assert_eq!(by_host_port.classify(phone, check), SignInResponse::Online);
    }

    #[test]
    fn a_device_has_joined_once_its_address_is_confirmed() {
        let mut server = DhcpServer::new([192, 168, 4, 1]);
        let mut out = [0u8; DHCP_REPLY_LEN];
        let mut request = [0u8; 300];
        request[0] = BOOTREQUEST;
        request[236..240].copy_from_slice(&DHCP_MAGIC);
        let options = |kind, ip: u8| [53, 1, kind, 50, 4, 192, 168, 4, ip, 255];
        for (kind, ip, joined) in [
            (DHCP_DISCOVER, 2, false),
            (DHCP_REQUEST, 9, false),
            (DHCP_REQUEST, 2, true),
        ] {
            request[240..250].copy_from_slice(&options(kind, ip));
            let len = server.handle(&request, &mut out).unwrap();
            assert_eq!(DhcpServer::grants_lease(&out[..len]), joined, "{kind} {ip}");
        }
        assert!(!DhcpServer::grants_lease(&[]));
        assert!(!DhcpServer::grants_lease(&out[..241]));
    }

    #[test]
    fn dhcp_discover_gets_an_offer_with_portal_options() {
        let mut server = DhcpServer::new(PORTAL);
        let mac = [2, 0, 0, 0, 0, 7];
        let mut out = [0u8; DHCP_REPLY_LEN];
        let len = server
            .handle(&dhcp_request(DHCP_DISCOVER, mac, &[]), &mut out)
            .unwrap();
        let reply = &out[..len];
        assert_eq!(reply[0], BOOTREPLY);
        assert_eq!(&reply[4..8], &0xdeadbeefu32.to_be_bytes());
        assert_eq!(&reply[16..20], &[192, 168, 4, 2]); // first lease
        assert_eq!(&reply[28..34], &mac);
        assert_eq!(
            option_value(&reply[DHCP_OPTIONS_AT..], 53),
            Some(&[DHCP_OFFER][..])
        );
        assert_eq!(
            option_value(&reply[DHCP_OPTIONS_AT..], 54),
            Some(&PORTAL[..])
        );
        assert_eq!(
            option_value(&reply[DHCP_OPTIONS_AT..], 3),
            Some(&PORTAL[..])
        );
        assert_eq!(
            option_value(&reply[DHCP_OPTIONS_AT..], 6),
            Some(&PORTAL[..])
        );
    }

    #[test]
    fn dhcp_request_for_offered_ip_is_acked_and_stable() {
        let mut server = DhcpServer::new(PORTAL);
        let mac = [2, 0, 0, 0, 0, 7];
        let mut out = [0u8; DHCP_REPLY_LEN];
        server
            .handle(&dhcp_request(DHCP_DISCOVER, mac, &[]), &mut out)
            .unwrap();
        let len = server
            .handle(
                &dhcp_request(DHCP_REQUEST, mac, &[50, 4, 192, 168, 4, 2]),
                &mut out,
            )
            .unwrap();
        assert_eq!(
            option_value(&out[DHCP_OPTIONS_AT..len], 53),
            Some(&[DHCP_ACK][..])
        );
        // Same client keeps the same address.
        let len = server
            .handle(&dhcp_request(DHCP_DISCOVER, mac, &[]), &mut out)
            .unwrap();
        assert_eq!(&out[..len][16..20], &[192, 168, 4, 2]);
    }

    #[test]
    fn dhcp_request_for_foreign_ip_is_nakked() {
        let mut server = DhcpServer::new(PORTAL);
        let mut out = [0u8; DHCP_REPLY_LEN];
        let len = server
            .handle(
                &dhcp_request(DHCP_REQUEST, [2, 0, 0, 0, 0, 9], &[50, 4, 10, 0, 0, 5]),
                &mut out,
            )
            .unwrap();
        assert_eq!(
            option_value(&out[DHCP_OPTIONS_AT..len], 53),
            Some(&[DHCP_NAK][..])
        );
    }

    #[test]
    fn dns_query_resolves_to_portal() {
        // Standard query for captive.apple.com A.
        let mut query = std::vec::Vec::new();
        query.extend_from_slice(&[0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        for label in ["captive", "apple", "com"] {
            query.push(label.len() as u8);
            query.extend_from_slice(label.as_bytes());
        }
        query.push(0);
        query.extend_from_slice(&[0, 1, 0, 1]);

        let mut out = [0u8; 128];
        let len = dns_answer(&query, PORTAL, &mut out).unwrap();
        let reply = &out[..len];
        assert_eq!(&reply[..2], &[0x12, 0x34]);
        assert_eq!(reply[2] & 0x80, 0x80); // response bit
        assert_eq!(&reply[6..8], &[0, 1]); // one answer
        assert_eq!(&reply[len - 4..], &PORTAL);
        // AAAA (and HTTPS-type) queries get an immediate empty NOERROR
        // instead of silence, or the phone's captive probe stalls out.
        let mut aaaa = query.clone();
        let qtype_at = len - 16 - 4; // question qtype offset
        aaaa[qtype_at + 1] = 28;
        let empty_len = dns_answer(&aaaa, PORTAL, &mut out).unwrap();
        let empty = &out[..empty_len];
        assert_eq!(empty[2] & 0x80, 0x80);
        assert_eq!(&empty[6..8], &[0, 0]); // zero answers
        assert_eq!(empty_len, len - 16); // question only, no answer record
    }

    #[test]
    fn parses_form_post() {
        let raw = b"POST /save HTTP/1.1\r\nHost: 192.168.4.1\r\nContent-Length: 33\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\nssid=latent.space&pass=a%26b+c%2F9";
        // Note: declared length 33 truncates the last byte on purpose below.
        let request = parse_request(&raw[..raw.len() - 1]).unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/save");
        let mut ssid_buf = [0u8; 32];
        let mut pass_buf = [0u8; 64];
        assert_eq!(
            form_value(request.body, "ssid", &mut ssid_buf),
            Some("latent.space")
        );
        assert_eq!(
            form_value(request.body, "pass", &mut pass_buf),
            Some("a&b c/")
        );
    }

    #[test]
    fn parses_streaming_head_before_body() {
        let raw =
            b"POST /upload?name=The%20Hobbit.epub HTTP/1.1\r\nContent-Length: 1048576\r\n\r\nPK..";
        let head = parse_request_head(raw).unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/upload?name=The%20Hobbit.epub");
        assert_eq!(head.content_length, 1_048_576);
        assert_eq!(&raw[head.body_start..], b"PK..");
        assert!(parse_request_head(b"POST /upload HTTP/1.1\r\nContent-").is_none());
    }

    /// The path is known once its line is whole and not a byte sooner: a
    /// session token cut short must not be compared as if it had all arrived.
    #[test]
    fn the_path_is_ready_when_its_line_ends() {
        let raw = b"POST /k3y/upload?name=a.epub HTTP/1.1\r\nContent-Length: 1\r\n\r\nP";
        let line_end = raw.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        for cut in 0..line_end {
            assert_eq!(request_line_path(&raw[..cut]), None, "cut at {cut}");
        }
        for cut in line_end..=raw.len() {
            let path = request_line_path(&raw[..cut]).unwrap();
            assert_eq!(path, b"/k3y/upload?name=a.epub", "cut at {cut}");
        }
        let head = parse_request_head(raw).unwrap();
        assert_eq!(request_line_path(raw), Some(head.path.as_bytes()));
        assert_eq!(request_line_path(b"\r\n\r\n"), None);
    }

    #[test]
    fn incomplete_request_keeps_reading() {
        assert!(parse_request(b"POST /save HTTP/1.1\r\nContent-Length: 5\r\n\r\nab").is_none());
        assert!(parse_request(b"GET / HTTP/1.1\r\n").is_none());
    }

    /// A length that overflows the buffer index is read as a body that has
    /// not arrived, not as a panic in the arithmetic.
    #[test]
    fn an_absurd_content_length_keeps_reading() {
        let raw = std::format!(
            "POST /save HTTP/1.1\r\nContent-Length: {}\r\n\r\nab",
            usize::MAX
        );
        assert!(parse_request(raw.as_bytes()).is_none());
    }

    /// Any client on the hotspot can send a datagram cut short anywhere in
    /// the question. Each cut is refused, not answered with a slice past the
    /// end of the packet.
    #[test]
    fn a_truncated_dns_query_is_refused() {
        let mut query = std::vec::Vec::new();
        query.extend_from_slice(&[0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
        for label in ["captive", "apple", "com"] {
            query.push(label.len() as u8);
            query.extend_from_slice(label.as_bytes());
        }
        query.push(0);
        query.extend_from_slice(&[0, 1, 0, 1]);

        let mut out = [0u8; 128];
        assert!(dns_answer(&query, PORTAL, &mut out).is_some());
        for cut in 12..query.len() {
            assert_eq!(
                dns_answer(&query[..cut], PORTAL, &mut out),
                None,
                "a query cut to {cut} of {} bytes",
                query.len()
            );
        }
    }
}
