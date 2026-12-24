//! Gives the shelf a name on the local network, `calendula.local`.
//!
//! The packets are `proto::mdns`; this is the socket and the timing. The
//! name is a convenience, so every failure here ends in serving without one.

use app_core::ShelfName;
use embassy_net::udp::{PacketMetadata, UdpMetadata, UdpSocket};
use embassy_net::{IpAddress, Ipv4Address, Stack};
use embassy_time::{with_deadline, with_timeout, Duration, Instant};
use proto::mdns::{self, Target, MAX_REPLY, MULTICAST_IP, PORT};

/// How long a multicast may take. With the link down nothing leaves the queue, and
/// `claim` would wait on it while nobody listens for the reader's Exit.
const MULTICAST_LIMIT: Duration = Duration::from_millis(250);
/// Longer, because the asker's hardware address may have to be found first.
/// When it is not, the stack holds the socket back for a second in all, so
/// this leaves the next multicast time to go out within its own limit.
const UNICAST_LIMIT: Duration = Duration::from_millis(900);

/// Memory for the socket and one packet each way, split from a loaned buffer.
pub struct MdnsBuffers {
    rx_meta: [PacketMetadata; 4],
    tx_meta: [PacketMetadata; 2],
    rx: &'static mut [u8],
    tx: &'static mut [u8],
    packet: &'static mut [u8],
    reply: &'static mut [u8],
}

const PACKET_BYTES: usize = 1024;
const TX_BYTES: usize = 2 * MAX_REPLY;
/// What [`MdnsBuffers::split`] needs. A busy network's packets run longer
/// than ours, and one that does not fit is dropped unread.
pub const MDNS_BUFFER_BYTES: usize = 2 * PACKET_BYTES + TX_BYTES + MAX_REPLY;

impl MdnsBuffers {
    pub fn split(buffer: &'static mut [u8]) -> Option<Self> {
        let (rx, buffer) = buffer.split_at_mut_checked(PACKET_BYTES)?;
        let (packet, buffer) = buffer.split_at_mut_checked(PACKET_BYTES)?;
        let (tx, buffer) = buffer.split_at_mut_checked(TX_BYTES)?;
        let (reply, _) = buffer.split_at_mut_checked(MAX_REPLY)?;
        Some(Self {
            rx_meta: [PacketMetadata::EMPTY; 4],
            tx_meta: [PacketMetadata::EMPTY; 2],
            rx,
            tx,
            packet,
            reply,
        })
    }

    pub fn open<'a>(&'a mut self, stack: Stack<'a>) -> Option<Mdns<'a>> {
        let group = Ipv4Address::from(MULTICAST_IP);
        if let Err(error) = stack.join_multicast_group(group) {
            crate::runtime_log!("mdns: cannot join the group ({:?})", error);
            return None;
        }
        let mut socket = UdpSocket::new(
            stack,
            &mut self.rx_meta,
            self.rx,
            &mut self.tx_meta,
            self.tx,
        );
        // mDNS requires a hop limit of 255, and some receivers check it.
        socket.set_hop_limit(Some(255));
        if socket.bind(PORT).is_err() {
            crate::runtime_log!("mdns: cannot bind");
            return None;
        }
        Some(Mdns {
            stack,
            socket,
            packet: self.packet,
            reply: self.reply,
        })
    }
}

pub struct Mdns<'a> {
    stack: Stack<'a>,
    socket: UdpSocket<'a>,
    packet: &'a mut [u8],
    reply: &'a mut [u8],
}

impl Mdns<'_> {
    /// The address the reader has now. The router can change it or take it
    /// away while the shelf is open. Without one the stack drops what is sent
    /// and says it went.
    fn ip(&self) -> Option<[u8; 4]> {
        Some(self.stack.config_v4()?.address.address().octets())
    }

    /// Settle on a name: the short one, or this reader's own when another
    /// device answers to that or is asking for it with a better claim. Takes
    /// three quarters of a second, which is how long the standard gives a
    /// holder to speak up. `None` when the network did not take the question.
    pub async fn claim(&mut self, device_tail: [u8; 3]) -> Option<ShelfName> {
        let shared = ShelfName::Shared;
        let mut label = [0u8; ShelfName::LEN];
        let label = shared.write_into(&mut label);
        for _ in 0..3 {
            let ip = self.ip()?;
            let len = mdns::encode_probe(label, ip, self.reply)?;
            if !self.multicast(len).await {
                crate::runtime_log!("mdns: could not ask for {}.local", label);
                return None;
            }
            let deadline = Instant::now() + Duration::from_millis(250);
            while let Ok(received) =
                with_deadline(deadline, self.socket.recv_from(self.packet)).await
            {
                let Ok((len, _)) = received else { continue };
                if mdns::names_a_rival(&self.packet[..len], label, ip) {
                    crate::runtime_log!("mdns: {}.local is taken", label);
                    return Some(ShelfName::Device(device_tail));
                }
            }
            if self.ip() != Some(ip) {
                crate::runtime_log!("mdns: lost the network while asking");
                return None;
            }
        }
        Some(shared)
    }

    /// Announce `name` and answer for it until the session ends.
    pub async fn answer(mut self, name: ShelfName) -> ! {
        let mut label = [0u8; ShelfName::LEN];
        let label = name.write_into(&mut label);
        crate::runtime_log!("mdns: answering for {}.local", label);
        let mut announcements = 2;
        let mut next = Instant::now();
        loop {
            if announcements > 0 && Instant::now() >= next {
                let len = self
                    .ip()
                    .and_then(|ip| mdns::encode_announcement(label, ip, self.reply));
                if let Some(len) = len {
                    self.multicast(len).await;
                }
                announcements -= 1;
                next = Instant::now() + Duration::from_secs(1);
            }
            let wait = if announcements > 0 {
                next
            } else {
                Instant::MAX
            };
            let Ok(Ok((len, from))) = with_deadline(wait, self.socket.recv_from(self.packet)).await
            else {
                continue;
            };
            let Some(ip) = self.ip() else { continue };
            let Some(reply) = mdns::handle_query(
                &self.packet[..len],
                from.endpoint.port,
                label,
                ip,
                self.reply,
            ) else {
                continue;
            };
            match reply.target {
                Target::Multicast => {
                    self.multicast(reply.len).await;
                }
                Target::Unicast => {
                    self.send(reply.len, from.endpoint.into(), UNICAST_LIMIT)
                        .await;
                }
            }
        }
    }

    async fn multicast(&mut self, len: usize) -> bool {
        let group = UdpMetadata::from((IpAddress::Ipv4(MULTICAST_IP.into()), PORT));
        self.send(len, group, MULTICAST_LIMIT).await
    }

    /// Whether the reply left the socket's queue within `limit`. The queue
    /// does not drop a datagram whose recipient cannot be found, and holds
    /// everything after it, so giving up on one empties the queue.
    async fn send(&mut self, len: usize, to: UdpMetadata, limit: Duration) -> bool {
        let sent = with_timeout(limit, async {
            let queued = self.socket.send_to(&self.reply[..len], to).await;
            self.socket.flush().await;
            queued.is_ok()
        })
        .await;
        sent.unwrap_or_else(|_| {
            self.socket.close();
            if self.socket.bind(PORT).is_err() {
                crate::runtime_log!("mdns: cannot bind again");
            }
            false
        })
    }
}
