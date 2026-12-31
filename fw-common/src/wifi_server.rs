//! Platform-neutral `embassy-net` Wi-Fi shelf HTTP server, onboarding portal,
//! and captive DHCP/DNS responders shared across firmware targets.
//!
//! Chip crates own `esp-radio` controller bring-up, station scan/join state
//! machines, and loaned-heap buffer allocation, then hand the initialized
//! network stack and static buffers into this module.

use crate::upload::{
    self, FileChange, Listing, ShelfPiece, UploadBegin, UploadChunk, UploadCommand,
};
use crate::{
    FirmwareAnswer, PowerEvent, StorageCommand, SyncCommand, SyncEvent, FIRMWARE_ANSWERS,
    POWER_EVENTS, SHELF_PIECES, STORAGE_COMMANDS, SYNC_COMMANDS, SYNC_EVENTS, UPLOAD_BEGINS,
    UPLOAD_CHUNKS, UPLOAD_INTERRUPTS, UPLOAD_RESULTS, UPLOAD_RETURNS, UPLOAD_SESSION_READY,
    UPLOAD_STOPPED, UPLOAD_STOP_REQUESTS, WIFI_STORAGE_RESULTS,
};
use app_core::{SyncError, WifiCredentials};
use embassy_futures::join::join3;
use embassy_futures::select::{select, Either};
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{IpAddress, Stack};
use embassy_time::{with_timeout, Duration, Instant};
use proto::captive;

pub const PORTAL_IP: [u8; 4] = [192, 168, 4, 1];
pub const PORTAL_SUBNET_PREFIX: u8 = 24;
pub const DNS_PORT: u16 = 53;
pub const DHCP_SERVER_PORT: u16 = 67;
pub const DHCP_CLIENT_PORT: u16 = 68;
pub const UPLOAD_STAGING_BUF_LEN: usize = 4096;
pub const DHCP_UDP_BUF_LEN: usize = 1536;
pub const DNS_UDP_BUF_LEN: usize = 1024;
pub const DNS_ANSWER_LEN: usize = 360;
const HOTSPOT_DHCP_UDP_BUF_LEN: usize = 1024;
const HOTSPOT_DNS_MIN_UDP_BUF_LEN: usize = 512;
pub const HOTSPOT_UDP_BUFFER_BYTES: usize = 2 * HOTSPOT_DHCP_UDP_BUF_LEN
    + captive::DHCP_REPLY_LEN
    + DNS_ANSWER_LEN
    + 2 * HOTSPOT_DNS_MIN_UDP_BUF_LEN;

/// Alphabet for the per-session portal PSK; lives in app-core next to
/// `PortalPsk` so the emulators' fixed demo value is host-tested against
/// it.
const PSK_ALPHABET: &[u8] = app_core::PSK_ALPHABET;

// mint_portal_psk's 6-bit draws can only reach indexes 0..=63; a longer
// alphabet would silently leave its tail characters unmintable.
const _: () = assert!(PSK_ALPHABET.len() <= 64);
const _: () = assert!(app_core::SHELF_TOKEN_ALPHABET.len() <= 64);

/// Caller-supplied RX/TX/reply byte buffers for a captive-portal UDP socket.
/// Allocated from the Wi-Fi session's loaned heap or scratch by the chip crate
/// so `fw-common` stays allocation-free and keeps large arrays out of the async
/// state machine.
pub struct SyncUdpBuffers {
    pub rx: &'static mut [u8],
    pub tx: &'static mut [u8],
    pub reply: &'static mut [u8],
}

/// Split the 4 KB `http_b` scratch buffer into captive DHCP and DNS socket and
/// reply buffers for the book hotspot.
pub fn split_hotspot_udp_buffers(
    scratch: &'static mut [u8],
) -> Option<(SyncUdpBuffers, SyncUdpBuffers)> {
    let (dhcp_rx, rest) = scratch.split_at_mut_checked(HOTSPOT_DHCP_UDP_BUF_LEN)?;
    let (dhcp_tx, rest) = rest.split_at_mut_checked(HOTSPOT_DHCP_UDP_BUF_LEN)?;
    let (dhcp_reply, rest) = rest.split_at_mut_checked(captive::DHCP_REPLY_LEN)?;
    let (dns_reply, rest) = rest.split_at_mut_checked(DNS_ANSWER_LEN)?;
    if rest.len() < 2 * HOTSPOT_DNS_MIN_UDP_BUF_LEN {
        return None;
    }
    let (dns_rx, dns_tx) = rest.split_at_mut(rest.len() / 2);
    Some((
        SyncUdpBuffers {
            rx: dhcp_rx,
            tx: dhcp_tx,
            reply: dhcp_reply,
        },
        SyncUdpBuffers {
            rx: dns_rx,
            tx: dns_tx,
            reply: dns_reply,
        },
    ))
}

/// Caller-supplied static/loaned buffers for the shelf HTTP upload server.
pub struct UploadServerBuffers {
    pub tcp_rx: &'static mut [u8],
    pub tcp_tx: &'static mut [u8],
    pub request_buf: &'static mut [u8],
    pub staging: [&'static mut [u8]; 2],
}

/// What the shelf server says to a request without this session's token.
#[derive(Clone, Copy)]
pub enum Strangers<'a> {
    /// Say only that the page does not exist.
    Refuse,
    /// Point to the reader's screen. On the reader's own hotspot, a phone's
    /// sign-in sheet sends this request.
    Direct(&'a core::cell::RefCell<captive::SignInCheck>),
}

/// Caller-supplied static/loaned buffers for the onboarding portal HTTP server.
pub struct PortalHttpBuffers {
    pub tcp_rx: &'static mut [u8],
    pub tcp_tx: &'static mut [u8],
    pub request_buf: &'static mut [u8],
    pub network_options: &'static mut [u8],
    pub network_options_len: usize,
}

/// Platform callbacks needed by the shared upload server.
#[derive(Clone, Copy)]
pub struct WifiServerHooks {
    /// Returns `(used_bytes, free_bytes)` from the Wi-Fi session heap for
    /// post-upload slack logging.
    pub heap_stats: fn() -> (usize, usize),
}

/// Mutable upload-session context exposed to [`ExtraUploadRoutes`] handlers.
pub struct UploadSessionContext<'a> {
    pool: &'a mut heapless::Vec<&'static mut [u8], 2>,
    browser_activity: &'a mut Option<Instant>,
}

impl UploadSessionContext<'_> {
    pub async fn ensure_upload_session(&mut self) {
        ensure_upload_session(self.browser_activity).await;
    }

    pub fn reclaim_upload_pipeline(&mut self) {
        reclaim_upload_pipeline(self.pool);
    }
}

/// Optional extra HTTP route handler (e.g., `fw-c3`'s `powercut-selftest`
/// endpoints). Normal builds use [`NoExtraRoutes`], which compiles away to
/// nothing.
pub trait ExtraUploadRoutes {
    /// Handle a non-standard request before the built-in shelf routes run.
    ///
    /// Return `true` if the route was handled and a response was written to
    /// `socket`, or `false` to fall through to the built-in shelf routes
    /// without mutating `path`.
    fn handle<'a, 's>(
        &'a mut self,
        socket: &'a mut TcpSocket<'s>,
        is_post: bool,
        path: &'a mut [u8],
        ctx: UploadSessionContext<'a>,
    ) -> impl core::future::Future<Output = bool> + 'a
    where
        's: 'a;
}

/// Zero-sized no-op [`ExtraUploadRoutes`] for normal firmware builds.
pub struct NoExtraRoutes;

impl ExtraUploadRoutes for NoExtraRoutes {
    async fn handle<'a, 's>(
        &'a mut self,
        _socket: &'a mut TcpSocket<'s>,
        _is_post: bool,
        _path: &'a mut [u8],
        _ctx: UploadSessionContext<'a>,
    ) -> bool
    where
        's: 'a,
    {
        false
    }
}

/// Mints the onboarding hotspot's WPA2 PSK for this portal session from
/// the hardware RNG. Home credentials POST to /save over the hotspot
/// link, so it must not be open; and a PSK fixed at build time would be
/// public — committed to the repo or extractable from the released
/// firmware.bin — so it is drawn fresh here and travels only on the
/// screen's QR. Six-bit rejection sampling keeps the draw uniform over
/// the 55-character alphabet.
pub fn mint_portal_psk(next_u32: impl FnMut() -> u32) -> app_core::PortalPsk {
    // Every byte was drawn from PSK_ALPHABET, so validation cannot fail.
    app_core::PortalPsk::new(draw_secret(PSK_ALPHABET, next_u32)).expect("minted PSK must be valid")
}

/// Mints the token this serving session's address carries, drawn the way
/// [`mint_portal_psk`] draws its password.
pub fn mint_shelf_token(next_u32: impl FnMut() -> u32) -> app_core::ShelfToken {
    app_core::ShelfToken::new(draw_secret(app_core::SHELF_TOKEN_ALPHABET, next_u32))
        .expect("every byte was drawn from the token alphabet")
}

fn draw_secret<const N: usize>(alphabet: &[u8], mut next_u32: impl FnMut() -> u32) -> [u8; N] {
    let mut bytes = [0u8; N];
    let mut filled = 0;
    while filled < N {
        for byte in next_u32().to_le_bytes() {
            let draw = (byte & 0x3F) as usize;
            if draw < alphabet.len() && filled < N {
                bytes[filled] = alphabet[draw];
                filled += 1;
            }
        }
    }
    bytes
}

pub fn send_event(event: SyncEvent) {
    if SYNC_EVENTS.try_send(event).is_err() {
        crate::runtime_log!("wifi: sync event queue full");
    }
}

/// Persist the AP this session actually associated through, when it is not
/// already what the card holds.
///
/// Taken from what the radio reported on association rather than assumed
/// from the plan, because the scan path chooses an AP this task never names
/// — that choice is exactly what is worth remembering. Comparing against
/// the card's copy rather than the session's working hint keeps a repeat
/// session from spending an SD write to store what is already there, while
/// still writing after a scan corrected a stale hint.
pub async fn record_ap_hint(
    ssid: &str,
    learned: app_core::WifiApHint,
    stored: Option<app_core::WifiApHint>,
) {
    if stored == Some(learned) {
        return;
    }
    let Some(ssid) = app_core::WifiSsid::new(ssid) else {
        return;
    };
    crate::runtime_log!(
        "wifi: learned ap channel={} bssid={:02x?}",
        learned.channel,
        learned.bssid
    );
    STORAGE_COMMANDS
        .send(StorageCommand::StoreWifiApHint {
            ssid,
            hint: learned,
        })
        .await;
}

/// All Wi-Fi exits must flush pending frontlight settings and close any open
/// SD upload writer before reset, even in the onboarding portal or after a
/// failed join.
pub async fn persist_frontlight_before_exit() -> bool {
    loop {
        let changed = crate::latest_frontlight_change().is_some()
            || crate::UPLOAD_FRONTLIGHT_SAVE_FAILED.load(portable_atomic::Ordering::Acquire);
        match upload::frontlight_exit_action(upload::session_state(), changed) {
            upload::FrontlightExitAction::Done => return true,
            upload::FrontlightExitAction::WaitForClosing => {
                UPLOAD_SESSION_READY.wait().await;
            }
            upload::FrontlightExitAction::StartSession => {
                // The radio loan prevents ordinary queued storage writes.
                // Start the existing SD upload writer solely for its
                // durable frontlight teardown and acknowledgement.
                // The display task can enter and close the session (e.g. if
                // Sleep is already queued) before this task is scheduled.
                // A single readiness notification means state has changed;
                // re-evaluate it instead of waiting forever for Active.
                UPLOAD_SESSION_READY.try_take();
                STORAGE_COMMANDS.send(StorageCommand::ReceiveUpload).await;
                UPLOAD_SESSION_READY.wait().await;
            }
            upload::FrontlightExitAction::StopSession => {
                UPLOAD_STOP_REQUESTS.send(()).await;
                return UPLOAD_STOPPED.receive().await;
            }
        }
    }
}

fn exit_blocked_error(firmware_armed: bool) -> SyncError {
    if firmware_armed {
        SyncError::FirmwareArmed
    } else {
        SyncError::Storage
    }
}

/// Exit during the serving phase defers the reset until any in-flight book
/// finishes writing (bounded) and any pending frontlight edit is persisted.
/// Refuses reset on SD failure and allows the next Exit to retry.
pub async fn exit_after_uploads(reset_now: fn() -> !) -> ! {
    let mut firmware_armed = false;
    loop {
        match SYNC_COMMANDS.receive().await {
            cmd @ (SyncCommand::Exit | SyncCommand::RestartForFirmware) => {
                firmware_armed |= matches!(cmd, SyncCommand::RestartForFirmware);
                if persist_frontlight_before_exit().await {
                    reset_now();
                }
                crate::runtime_log!("wifi: exit refused; frontlight settings not persisted");
                send_event(SyncEvent::Failed(exit_blocked_error(firmware_armed)));
            }
            SyncCommand::InstallFirmware => FIRMWARE_ANSWERS.signal(FirmwareAnswer::Install),
            SyncCommand::DiscardFirmware => FIRMWARE_ANSWERS.signal(FirmwareAnswer::Discard),
            SyncCommand::Start | SyncCommand::StartHotspot => {}
        }
    }
}

pub async fn park_until_exit(reset_now: fn() -> !) -> ! {
    // No Wi-Fi phase may bypass the upload/frontlight durability barrier.
    exit_after_uploads(reset_now).await
}

// ------------------------------------------------------------------
// Book upload server
// ------------------------------------------------------------------

pub const UPLOAD_PAGE: &str = concat!(
    r##"<!doctype html><html><head>"##,
    r##"<meta charset=utf-8>"##,
    // No icon to ask for: every request takes the reader's one connection.
    r##"<link rel=icon href='data:,'>"##,
    r##"<meta name=viewport content="width=device-width,initial-scale=1">"##,
    r##"<title>Books · CalendulaOS</title><style>"##,
    r##"body{font-family:Georgia,'Times New Roman',serif;margin:3em auto;"##,
    r##"max-width:26em;padding:0 1.2em;color:#1a1a1a;background:#fbfbf8}"##,
    r##"h2{font-size:.8em;font-weight:600;letter-spacing:.25em;"##,
    r##"text-transform:uppercase;margin:2.2em 0 .8em}"##,
    r##"h2:first-of-type{margin-top:.5em}"##,
    r##"h2:before{content:'— '}"##,
    r##"ul{list-style:none;margin:0;padding:0}"##,
    r##"li{display:flex;align-items:baseline;justify-content:space-between;"##,
    r##"gap:1em;padding:.45em 0;border-bottom:1px dotted #bbb}"##,
    r##"li i{color:#777}"##,
    r##".del{font:inherit;font-size:.7em;letter-spacing:.2em;text-transform:uppercase;"##,
    r##"color:#888;background:none;border:0;padding:0;white-space:nowrap;cursor:pointer}"##,
    r##".del:hover,.del:focus{color:#1a1a1a}"##,
    r##"#drop{display:block;width:100%;font:inherit;font-style:italic;background:none;"##,
    r##"border:1px dashed #999;border-radius:3px;padding:2.2em 1em;"##,
    r##"text-align:center;color:#666;cursor:pointer}"##,
    r##"#drop.over{border-color:#1a1a1a;color:#1a1a1a}"##,
    r##"progress{width:7em;height:.45em;accent-color:#1a1a1a}"##,
    r##"footer{margin-top:3em;text-align:center;font-style:italic;"##,
    r##"color:#777;font-size:.85em}"##,
    r##"</style></head><body>"##,
    r##"<h2>Books</h2><ul id=shelf><li><i>reading the card …</i></li></ul>"##,
    r##"<h2>Font</h2><ul id=font></ul>"##,
    r##"<h2>Add books, a font or an update</h2>"##,
    r##"<button id=drop type=button>drop EPUB, .fnt or .bin files here — or click to choose</button>"##,
    r##"<input id=files type=file accept=.epub,.fnt,.bin multiple hidden>"##,
    r##"<ul id=queue></ul>"##,
    r##"<footer>changes appear on the reader after it restarts ·"##,
    r##" press <b>done</b> there to finish</footer>"##,
    r##"<script>"##,
    r##"const shelf=document.getElementById('shelf'),"##,
    r##"font=document.getElementById('font'),"##,
    r##"queue=document.getElementById('queue'),"##,
    r##"drop=document.getElementById('drop'),"##,
    r##"input=document.getElementById('files'),"##,
    r##"dash=' '+String.fromCharCode(8212)+' ',"##,
    r##"pause=()=>new Promise(d=>setTimeout(d,800)),"##,
    // The session's secret is the first part of the address this page was
    // opened at. Reading it from there keeps the page itself a constant and
    // the secret out of a saved copy of it.
    r##"base='/'+location.pathname.split('/')[1];"##,
    // The reader serves one connection at a time and listens again only
    // after closing the last connection, so every request waits its turn in
    // one queue with a pause between turns to let the reader return to accept.
    r##"let tail=Promise.resolve();"##,
    r##"function later(job){const run=tail.then(job);tail=run.then(pause,pause);return run}"##,
    r##"function row(label){const li=document.createElement('li');"##,
    r##"const span=document.createElement('span');span.textContent=label;"##,
    r##"li.appendChild(span);return li}"##,
    r##"function note(li,text){let n=li.querySelector('.note');"##,
    r##"if(!n){n=document.createElement('span');n.className='note';li.appendChild(n)}"##,
    r##"n.textContent=text}"##,
    r##"async function read(path){let text=null;"##,
    r##"for(let i=0;i<10&&text===null;i++){try{"##,
    r##"const r=await fetch(base+path);if(r.ok)text=await r.text();}"##,
    r##"catch(e){}if(text===null)await pause()}return text}"##,
    // The one custom font, as `size|name`. A file the reader cannot use has
    // no name, and is shown so that it can be removed. Returns `null` when
    // the card did not answer, `''` when the slot is empty, or the label.
    r##"function showFont(text){font.textContent='';"##,
    r##"if(text===null){font.appendChild(row('the card did not answer'));return null}"##,
    r##"if(!text){font.appendChild(row('none added'));return ''}"##,
    r##"const name=text.slice(text.indexOf('|')+1)||'a file the reader cannot use';"##,
    r##"const li=row(name);const b=document.createElement('button');"##,
    r##"b.type='button';b.className='del';b.textContent='remove';b.onclick=()=>{"##,
    r##"if(!confirm('Remove '+name+' from the card?'))return;"##,
    r##"b.disabled=true;const token=Math.floor(Math.random()*1e9)+1;"##,
    r##"later(async()=>{const cur=await read('/fonts');"##,
    r##"if(cur===null){if(li.isConnected){b.disabled=false;note(li,dash+'not removed')}else showFont(null);return}"##,
    r##"if(cur!==text){showFont(cur);if(font.firstChild)note(font.firstChild,dash+'font changed');return}"##,
    r##"await pause();let ok=false;const end=Date.now()+25000;"##,
    r##"for(let i=0;i<10&&Date.now()<end;i++){try{"##,
    r##"ok=(await fetch(base+'/font-delete?token='+token,{method:'POST'})).ok;break}"##,
    r##"catch(e){if(i<9&&Date.now()<end)await pause()}}"##,
    r##"if(ok)later(loadFont);else{b.disabled=false;note(li,dash+'not removed')}})};"##,
    r##"li.appendChild(b);font.appendChild(li);return name}"##,
    r##"async function loadFont(){return showFont(await read('/fonts'))}"##,
    r##"async function load(){const text=await read('/list');"##,
    r##"if(text===null){shelf.textContent='';"##,
    r##"shelf.appendChild(row('— the card did not answer —'));return}"##,
    r##"shelf.textContent='';"##,
    r##"const lines=text.split(String.fromCharCode(10)).filter(Boolean);"##,
    // Applied in order: a later line can take a book back off the shelf or
    // list it again. A line ends in the book's size, so whatever is left in
    // the middle is the title, separators and all.
    r##"const books=new Map();let missing=0;for(const line of lines){"##,
    r##"const p=line.split('|');"##,
    r##"if(p[0]==='!TRUNCATED'){missing=p[2]-p[1];continue}"##,
    r##"if(p[0][0]==='-'){books.delete(p[0][1]+'|'+p[1]);continue}"##,
    // A book in a folder has no alias, and two there can read the same. No
    // later line names one, so each gets a key of its own.
    r##"const key=p[0]==='F'?{}:p[0]+'|'+p[1];books.delete(key);"##,
    r##"books.set(key,[p[0],p[1],p.slice(2,-1).join('|')])}"##,
    r##"if(!books.size&&!missing){shelf.appendChild(row('— nothing yet —'))}"##,
    r##"for(const[flag,open,label]of books.values()){"##,
    r##"if(flag==='F'){shelf.appendChild(row(open+' / '+label));continue}"##,
    r##"const li=row(label||open);"##,
    r##"const b=document.createElement('button');b.type='button';b.className='del';"##,
    r##"b.textContent='remove';b.onclick=()=>{"##,
    r##"if(!confirm('Remove '+(label||open)+' from the card?'))return;"##,
    r##"b.disabled=true;const token=Math.floor(Math.random()*1e9)+1;"##,
    r##"later(async()=>{let ok=false;const end=Date.now()+25000;"##,
    r##"for(let i=0;i<10&&Date.now()<end;i++){try{"##,
    r##"const r=await fetch(base+'/delete?name='+encodeURIComponent(open)+"##,
    r##"(flag==='R'?'&root=1':'')+'&token='+token,{method:'POST'});"##,
    r##"ok=r.ok;break}"##,
    r##"catch(e){if(i<9&&Date.now()<end)await pause()}}"##,
    r##"if(ok)li.remove();else{b.disabled=false;note(li,dash+'not removed')}})};"##,
    r##"li.appendChild(b);shelf.appendChild(li)}"##,
    r##"if(missing)shelf.appendChild(row(dash+missing+"##,
    r##"' more could not be listed'+dash))}"##,
    // The list is read again once the last of the waiting books is in.
    r##"let sending=0;"##,
    r##"function send(files){for(const f of [...files]){"##,
    r##"const pack=/\.fnt$/i.test(f.name),firmware=/\.bin$/i.test(f.name);"##,
    r##"sending++;const li=row(f.name);const bar=document.createElement('progress');"##,
    r##"bar.max=1;bar.value=0;li.appendChild(bar);queue.appendChild(li);"##,
    // The reader listens again only after it has closed the last connection,
    // so a turn that starts at once can be refused, as the shelf's can. No
    // answer and no byte sent is that refusal, and is tried again; anything
    // else is not, though a resend would be safe: a cut-off book is
    // discarded, and one stored but unanswered is replaced by its own bytes.
    r##"later(async()=>{try{"##,
    r##"if(pack){const cur=await loadFont();"##,
    r##"if(cur===null){bar.remove();note(li,dash+'the card did not answer');return}"##,
    r##"if(cur&&!confirm('Replace '+cur+' with '+f.name+'?')){li.remove();return}"##,
    r##"await pause()}"##,
    r##"await new Promise(done=>{let tries=0;function go(){"##,
    r##"const xhr=new XMLHttpRequest();let sent=false;"##,
    r##"xhr.open('POST',base+(pack?'/font':firmware?'/firmware':'/upload')+'?name='+encodeURIComponent(f.name));"##,
    r##"xhr.upload.onprogress=e=>{if(e.loaded>0)sent=true;"##,
    r##"if(e.lengthComputable)bar.value=e.loaded/e.total};"##,
    r##"xhr.onloadend=()=>{if(xhr.status===0&&!sent&&++tries<10){setTimeout(go,800);return}"##,
    r##"bar.remove();note(li,xhr.status===200?(firmware?dash+'now answer on the reader':' ✓'):dash+(xhr.responseText||'failed'));"##,
    r##"done()};xhr.send(f)}go()})}"##,
    r##"finally{if(!--sending){later(load);later(loadFont)}}})}}"##,
    r##"drop.onclick=()=>input.click();"##,
    // Cleared once read, so picking the same file again (a retry after a
    // failure) is a change the browser reports.
    r##"input.onchange=()=>{send(input.files);input.value=''};"##,
    r##"drop.ondragover=e=>{e.preventDefault();drop.classList.add('over')};"##,
    r##"drop.ondragleave=()=>drop.classList.remove('over');"##,
    r##"drop.ondrop=e=>{e.preventDefault();drop.classList.remove('over');"##,
    r##"send(e.dataTransfer.files)};"##,
    // The shelf's own fetch holds the one connection too, so it takes the
    // first turn: a book dropped while the card is still being read waits.
    r##"later(load);later(loadFont);"##,
    r##"</script></body></html>"##,
);

/// The answer to any request without this session's token. It says the same
/// whatever was wrong, and points a person who typed only the IP address at
/// the rest of it.
const REFUSED_PAGE: &str = concat!(
    "<!doctype html><html lang=en><head><meta charset=utf-8>",
    "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
    "<title>CalendulaOS</title></head><body>",
    "<h1>Page not found</h1>",
    "<p>Open the full address shown on the reader's Wireless screen, ",
    "or scan the code there.</p></body></html>",
);

/// What a phone sees on joining the book hotspot. It does not give the
/// address away: the hotspot answers for every site, so a page left open in
/// the phone's browser could read this one.
const JOINED_PAGE: &str = concat!(
    "<!doctype html><html lang=en><head><meta charset=utf-8>",
    "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
    "<title>CalendulaOS</title></head><body>",
    "<h1>You are connected to the reader</h1>",
    "<p>The reader's screen now shows a new code and an address.</p>",
    "<p>Close this page and stay on this network. Then scan the code ",
    "with your camera, or type the address in your browser.</p>",
    "</body></html>",
);

/// Ensure an active SD upload session is ready, coordinating with any session
/// currently tearing down so commands do not begin against a dying session.
pub async fn ensure_upload_session(browser_activity: &mut Option<Instant>) {
    note_browser_activity(browser_activity);
    loop {
        match upload::session_state() {
            upload::SessionState::Active => {
                UPLOAD_INTERRUPTS.try_take();
                return;
            }
            upload::SessionState::Closing => {
                UPLOAD_SESSION_READY.wait().await;
            }
            upload::SessionState::Inactive => {
                // Sleep can tear down the writer before this task resumes.
                // Observe one notification and recheck the current state.
                UPLOAD_SESSION_READY.try_take();
                STORAGE_COMMANDS.send(StorageCommand::ReceiveUpload).await;
                UPLOAD_SESSION_READY.wait().await;
            }
        }
    }
}

/// Serve the browser book-shelf HTTP server on port 80 with standard routes.
pub async fn serve_uploads(
    stack: Stack<'static>,
    buffers: UploadServerBuffers,
    token: app_core::ShelfToken,
    hooks: WifiServerHooks,
) -> ! {
    serve_uploads_with_routes(
        stack,
        buffers,
        token,
        Strangers::Refuse,
        hooks,
        NoExtraRoutes,
    )
    .await
}

/// Serve the shelf on the reader's own hotspot. The screen moves from the
/// join code to the shelf's address when the first device joins.
pub async fn serve_hotspot(
    stack: Stack<'static>,
    dhcp: SyncUdpBuffers,
    dns: SyncUdpBuffers,
    buffers: UploadServerBuffers,
    token: app_core::ShelfToken,
    hooks: WifiServerHooks,
) -> ! {
    let sign_in = core::cell::RefCell::new(captive::SignInCheck::new());
    let mut waiting = true;
    let joined = async |lease: captive::DhcpLease| {
        if lease.fresh {
            sign_in.borrow_mut().reset_peer(lease.ip);
        }
        if waiting {
            note_browser_activity(&mut None);
            let address = app_core::ShelfAddress {
                ip: PORTAL_IP,
                token,
                name: None,
            };
            // Waits for room: no later event carries the token.
            SYNC_EVENTS.send(SyncEvent::Serving(address)).await;
            waiting = false;
        }
    };
    let shelf = serve_uploads_with_routes(
        stack,
        buffers,
        token,
        Strangers::Direct(&sign_in),
        hooks,
        NoExtraRoutes,
    );
    join3(
        serve_captive_dhcp(stack, dhcp, joined),
        serve_captive_dns(stack, dns),
        shelf,
    )
    .await;
    unreachable!()
}

/// Pick the HTTP response for a tokenless request and, if this response is the
/// hotspot note for a probed Apple sign-in sheet, return the client address and
/// generation to mark once writing and flushing succeed with an empty send queue.
fn plan_stranger_response(
    strangers: Strangers<'_>,
    peer: Option<[u8; 4]>,
    head: &[u8],
) -> (&'static str, &'static str, Option<([u8; 4], u16)>) {
    match strangers {
        Strangers::Refuse => ("404 Not Found", REFUSED_PAGE, None),
        Strangers::Direct(sign_in) => {
            let Some(ip) = peer else {
                return ("200 OK", JOINED_PAGE, None);
            };
            match sign_in.borrow_mut().classify(ip, head) {
                captive::SignInResponse::Online => ("200 OK", captive::APPLE_ONLINE_PAGE, None),
                captive::SignInResponse::Note => ("200 OK", JOINED_PAGE, None),
                captive::SignInResponse::SheetNote(generation) => {
                    ("200 OK", JOINED_PAGE, Some((ip, generation)))
                }
            }
        }
    }
}

/// `embassy-net`'s `TcpSocket::flush` returns `Ok(())` when a peer `RST`
/// closes the socket with unacknowledged bytes still queued in `smoltcp`'s
/// `tx_buffer`. Require an empty `send_queue` as well so only peer-ACKed
/// deliveries advance the captive sign-in check.
fn note_delivery_confirmed(wrote: bool, flushed: bool, send_queue: usize) -> bool {
    wrote && flushed && send_queue == 0
}

/// Serve the browser book-shelf HTTP server on port 80, allowing optional
/// build-specific routes to run ahead of the built-in shelf routes. Every
/// route, those included, answers only under `/<token>`.
pub async fn serve_uploads_with_routes<R: ExtraUploadRoutes>(
    stack: Stack<'static>,
    buffers: UploadServerBuffers,
    token: app_core::ShelfToken,
    strangers: Strangers<'_>,
    hooks: WifiServerHooks,
    mut extra_routes: R,
) -> ! {
    let UploadServerBuffers {
        tcp_rx,
        tcp_tx,
        request_buf,
        staging: [staging_a, staging_b],
    } = buffers;
    let mut pool: heapless::Vec<&'static mut [u8], 2> = heapless::Vec::new();
    let _ = pool.push(staging_a);
    let _ = pool.push(staging_b);
    let mut browser_activity = None;
    let mut delete_cache = proto::upload::DeleteTokenCache::new();
    let mut firmware_waiting = false;
    let mut firmware_armed = false;

    loop {
        upload::UPLOAD_IN_FLIGHT.store(false, portable_atomic::Ordering::SeqCst);
        let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
        socket.set_timeout(Some(Duration::from_secs(30)));
        let answer = match select(socket.accept(80), FIRMWARE_ANSWERS.wait()).await {
            Either::First(Ok(())) => None,
            Either::First(Err(_)) => continue,
            Either::Second(answer) => Some(answer),
        };
        if let Some(answer) = answer {
            upload::UPLOAD_IN_FLIGHT.store(true, portable_atomic::Ordering::SeqCst);
            if core::mem::take(&mut firmware_waiting) {
                firmware_armed |= answer_firmware(answer, &mut pool, &mut browser_activity).await;
            } else if answer == FirmwareAnswer::Install && !firmware_armed {
                // A sleep cut the upload off after the question was asked.
                send_event(SyncEvent::Failed(SyncError::Storage));
            }
            continue;
        }
        let peer = socket.remote_endpoint().map(|endpoint| {
            let IpAddress::Ipv4(ip) = endpoint.addr;
            ip.octets()
        });
        // Left by a writer that closed before this connection opened. The
        // wait for headers below would take it for this request's own.
        if UPLOAD_INTERRUPTS.try_take().is_some() {
            reclaim_upload_pipeline(&mut pool);
        }

        let mut filled = 0;
        let mut admitted = false;
        let head = loop {
            if filled == request_buf.len() {
                break None;
            }
            let read = match select(
                socket.read(&mut request_buf[filled..]),
                UPLOAD_INTERRUPTS.wait(),
            )
            .await
            {
                Either::First(Ok(read)) => read,
                Either::First(Err(_)) => break None,
                // Nothing is pipelined while headers trickle in, but a
                // consumed signal obliges the cleanup here (the post-parse
                // check below can no longer see it).
                Either::Second(()) => {
                    reclaim_upload_pipeline(&mut pool);
                    // Without the token yet, this may be a stalled client.
                    // Dropping it frees this serial server for the retry
                    // that follows a cancelled sleep.
                    if !admitted {
                        break None;
                    }
                    // The writer that closed was not this request's. The
                    // reclaim dropped the flag, so raise it again.
                    upload::UPLOAD_IN_FLIGHT.store(true, portable_atomic::Ordering::SeqCst);
                    continue;
                }
            };
            if read == 0 {
                break None;
            }
            filled += read;
            // Before the headers are in, since those can be slow.
            if !admitted {
                admitted = admit_request(&request_buf[..filled], token, &mut browser_activity);
            }
            if let Some(head) = captive::parse_request_head(&request_buf[..filled]) {
                break Some((
                    head.method.len(),
                    head.path.len(),
                    head.content_length,
                    head.body_start,
                ));
            }
        };
        let Some((method_len, path_len, content_length, body_start)) = head else {
            socket.close();
            continue;
        };
        // Ahead of everything else, so a refused request can neither open a
        // card session nor keep the reader awake. The routes below then see
        // the path that follows the token, with its query in place.
        let full_path_at = method_len + 1;
        let Some(prefix) = request_buf
            .get(full_path_at..full_path_at + path_len)
            .and_then(|path| token.strip_path_prefix(path))
        else {
            let (status, page, record_sheet_for) =
                plan_stranger_response(strangers, peer, &request_buf[..body_start]);
            let wrote = write_http_response(&mut socket, status, page).await.is_ok();
            let unread = content_length.saturating_sub(filled - body_start);
            let read = async |buf: &mut [u8]| socket.read(buf).await.unwrap_or(0);
            let _ = with_timeout(REFUSED_BODY_LIMIT, discard_body(read, request_buf, unread)).await;
            socket.close();
            let flushed = matches!(
                with_timeout(Duration::from_secs(2), socket.flush()).await,
                Ok(Ok(()))
            );
            if note_delivery_confirmed(wrote, flushed, socket.send_queue()) {
                if let (Strangers::Direct(sign_in), Some((ip, generation))) =
                    (strangers, record_sheet_for)
                {
                    sign_in.borrow_mut().record_note_delivered(ip, generation);
                }
            }
            continue;
        };
        let path_at = full_path_at + prefix;
        let path_len = path_len - prefix;
        note_browser_activity(&mut browser_activity);
        // A sleep-ended session may have died while this server was idle
        // (or between requests): consume the interrupt now so this request
        // starts a fresh session instead of feeding a writer that is gone.
        if UPLOAD_INTERRUPTS.try_take().is_some() {
            reclaim_upload_pipeline(&mut pool);
            // The reclaim dropped the flag this request still needs.
            upload::UPLOAD_IN_FLIGHT.store(true, portable_atomic::Ordering::SeqCst);
        }
        // Reborrow the pieces by index so the buffer stays usable for the
        // body bytes that arrived with the headers.
        let is_post = request_buf.get(..method_len).is_some_and(|m| m == b"POST");

        let handled_extra = if let Some(path_mut) = request_buf.get_mut(path_at..path_at + path_len)
        {
            let ctx = UploadSessionContext {
                pool: &mut pool,
                browser_activity: &mut browser_activity,
            };
            extra_routes
                .handle(&mut socket, is_post, path_mut, ctx)
                .await
        } else {
            false
        };

        if !handled_extra {
            let path = request_buf.get(path_at..path_at + path_len).unwrap_or(b"/");
            let route = path.split(|&b| b == b'?').next().unwrap_or(b"/");
            let is_upload_post = is_post && route == b"/upload";
            let listing = match route {
                b"/list" => Some(Listing::Books),
                b"/fonts" => Some(Listing::Font),
                _ => None,
            };
            let is_font_install = is_post && route == b"/font";
            let is_font_delete = is_post && route == b"/font-delete";
            let is_firmware = is_post && route == b"/firmware";
            let is_delete = is_post && route == b"/delete";

            if let Some(what) = listing {
                if !send_shelf_list(what, &mut socket, &mut pool, &mut browser_activity).await {
                    let _ = write_http_response(&mut socket, "503 Service Unavailable", "no list")
                        .await;
                }
            } else if is_firmware && (firmware_waiting || firmware_armed) {
                // The screen names the image that waits or is already armed, so
                // another must not take its place there.
                let reason = if firmware_armed {
                    "restart the reader to install the queued update"
                } else {
                    "answer the question on the reader first"
                };
                let _ = write_http_response(&mut socket, "409 Conflict", reason).await;
            } else if is_font_install || is_firmware {
                ensure_upload_session(&mut browser_activity).await;
                let len = u32::try_from(content_length).unwrap_or(u32::MAX);
                let change = if is_firmware {
                    FileChange::StageFirmware { len }
                } else {
                    FileChange::InstallFont { len }
                };
                let outcome = stream_body(
                    &mut socket,
                    request_buf,
                    body_start..filled,
                    content_length,
                    UploadCommand::File(change),
                    &mut pool,
                    &mut browser_activity,
                    hooks,
                )
                .await;
                firmware_waiting |= is_firmware && outcome.is_done();
                let (status, body) = match outcome {
                    upload::Outcome::Done => ("200 OK", "done"),
                    upload::Outcome::Pending(note) => ("202 Accepted", note),
                    upload::Outcome::Failed(reason) => ("422 Unprocessable Content", reason),
                    upload::Outcome::Uncertain => ("500 Internal Server Error", "unknown state"),
                };
                let _ = write_http_response(&mut socket, status, body).await;
            } else if is_font_delete {
                let token = proto::upload::parse_u32_param(path, b"token");
                let font_key = font_delete_key();
                let arrival_ms = Instant::now().as_millis();
                let (status, body) = if token
                    .is_some_and(|t| delete_cache.is_duplicate(&font_key, false, t, arrival_ms))
                {
                    // This font removal already completed. Do not repeat it against the
                    // card, which could remove a replacement installed since.
                    ("200 OK", "done")
                } else if token.is_some() && delete_cache.is_full(arrival_ms) {
                    ("503 Service Unavailable", "capacity exhausted")
                } else {
                    ensure_upload_session(&mut browser_activity).await;
                    UPLOAD_BEGINS
                        .send(UploadCommand::File(FileChange::RemoveFont))
                        .await;
                    match change_outcome(&mut pool).await {
                        upload::Outcome::Done => {
                            if let Some(token) = token {
                                let completed_ms = Instant::now().as_millis();
                                let _ = delete_cache.record_success(
                                    font_key,
                                    false,
                                    token,
                                    completed_ms,
                                    proto::upload::DELETE_TOKEN_RETENTION_MS,
                                );
                            }
                            ("200 OK", "done")
                        }
                        upload::Outcome::Pending(note) => ("202 Accepted", note),
                        upload::Outcome::Failed(reason) => ("422 Unprocessable Content", reason),
                        upload::Outcome::Uncertain => {
                            ("500 Internal Server Error", "unknown state")
                        }
                    }
                };
                let _ = write_http_response(&mut socket, status, body).await;
            } else if is_delete {
                let mut path_bytes = request_buf.get_mut(path_at..path_at + path_len);
                let in_books = path_bytes
                    .as_ref()
                    .map(|p| !proto::upload::has_query_param(p, b"root=1"))
                    .unwrap_or(true);
                let token = path_bytes
                    .as_ref()
                    .and_then(|p| proto::upload::parse_u32_param(p, b"token"));
                let name = path_bytes
                    .as_mut()
                    .and_then(|p| proto::upload::raw_query_name(p))
                    .and_then(|decoded| valid_short_name(decoded));
                let arrival_ms = Instant::now().as_millis();
                let (status, body) = match (name, token) {
                    (Some(name), Some(token))
                        if delete_cache.is_duplicate(&name, in_books, token, arrival_ms) =>
                    {
                        // This deletion already completed. Do not repeat it against the card,
                        // which could delete a newly uploaded replacement book reusing the same alias.
                        ("200 OK", "deleted")
                    }
                    (Some(name), token) => {
                        // If capacity is exhausted by active unexpired tokens, fail safely
                        // rather than silently deleting without idempotency protection.
                        if token.is_some() && delete_cache.is_full(arrival_ms) {
                            ("503 Service Unavailable", "capacity exhausted")
                        } else {
                            ensure_upload_session(&mut browser_activity).await;
                            UPLOAD_BEGINS
                                .send(UploadCommand::Change(UploadBegin {
                                    name: name.clone(),
                                    long_name: proto::upload::UploadFilename::new(),
                                    delete: true,
                                    in_books,
                                    legacy: None,
                                }))
                                .await;
                            if change_outcome(&mut pool).await.is_done() {
                                if let Some(token) = token {
                                    let completed_ms = Instant::now().as_millis();
                                    let _ = delete_cache.record_success(
                                        name,
                                        in_books,
                                        token,
                                        completed_ms,
                                        proto::upload::DELETE_TOKEN_RETENTION_MS,
                                    );
                                }
                                ("200 OK", "deleted")
                            } else {
                                ("404 Not Found", "failed")
                            }
                        }
                    }
                    _ => ("404 Not Found", "failed"),
                };
                let _ = write_http_response(&mut socket, status, body).await;
            } else if is_upload_post {
                let client_name = request_buf
                    .get_mut(path_at..path_at + path_len)
                    .and_then(proto::upload::raw_query_name)
                    .map(|s| &*s)
                    .unwrap_or(b"book");
                // The long name is the whole of what this layer decides. The
                // 8.3 alias FAT needs alongside it is chosen by the installer,
                // which is the only place that can see which aliases are free.
                // Where the same book would be if it were uploaded before long
                // names existed: that alias plus the identity its sidecar
                // carries. The installer uses it only when nothing on the shelf
                // holds the long name.
                let legacy = Some(upload_store::install::LegacyKey {
                    alias: upload::sanitized_name(client_name),
                    identity: upload::hash_identity(client_name),
                });
                let begin = UploadBegin {
                    name: upload::UploadName::new(),
                    long_name: proto::upload::wireless_epub_filename(client_name),
                    delete: false,
                    in_books: true,
                    legacy,
                };

                ensure_upload_session(&mut browser_activity).await;
                let leftover_range = body_start..filled;
                crate::runtime_log!("upload: '{}'", begin.long_name);
                let ok = stream_body(
                    &mut socket,
                    request_buf,
                    leftover_range,
                    content_length,
                    UploadCommand::Change(begin),
                    &mut pool,
                    &mut browser_activity,
                    hooks,
                )
                .await
                .is_done();
                let _ = write_http_response(
                    &mut socket,
                    if ok {
                        "200 OK"
                    } else {
                        "507 Insufficient Storage"
                    },
                    if ok { "stored" } else { "failed" },
                )
                .await;
            } else {
                let _ = write_http_response(&mut socket, "200 OK", UPLOAD_PAGE).await;
            }
        }
        socket.close();
        let _ = with_timeout(Duration::from_secs(2), socket.flush()).await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirmwareAnswerEffect {
    None,
    RestartForFirmware,
    Failed(SyncError),
}

fn firmware_answer_effect(
    answer: FirmwareAnswer,
    outcome: upload::Outcome,
) -> FirmwareAnswerEffect {
    match (answer, outcome) {
        // Save the light setting before the reset and remember that the trigger
        // is already armed if the barrier refuses to restart.
        (FirmwareAnswer::Install, upload::Outcome::Done) => {
            FirmwareAnswerEffect::RestartForFirmware
        }
        (FirmwareAnswer::Discard, upload::Outcome::Done) => FirmwareAnswerEffect::None,
        (FirmwareAnswer::Install, upload::Outcome::Uncertain) => {
            FirmwareAnswerEffect::Failed(SyncError::FirmwareUncertain)
        }
        (
            _,
            upload::Outcome::Pending(_) | upload::Outcome::Failed(_) | upload::Outcome::Uncertain,
        ) => FirmwareAnswerEffect::Failed(SyncError::Storage),
    }
}

/// Carry out what the person at the reader decided about the staged image.
/// Returns `true` when the trigger is now armed on the card.
async fn answer_firmware(
    answer: FirmwareAnswer,
    pool: &mut heapless::Vec<&'static mut [u8], 2>,
    browser_activity: &mut Option<Instant>,
) -> bool {
    ensure_upload_session(browser_activity).await;
    let change = match answer {
        FirmwareAnswer::Install => FileChange::ArmFirmware,
        FirmwareAnswer::Discard => FileChange::DiscardFirmware,
    };
    UPLOAD_BEGINS.send(UploadCommand::File(change)).await;
    let outcome = change_outcome(pool).await;
    match firmware_answer_effect(answer, outcome) {
        FirmwareAnswerEffect::None => false,
        FirmwareAnswerEffect::RestartForFirmware => {
            SYNC_COMMANDS.send(SyncCommand::RestartForFirmware).await;
            true
        }
        FirmwareAnswerEffect::Failed(error) => {
            send_event(SyncEvent::Failed(error));
            false
        }
    }
}

/// Wait for the card's owner to finish a change. A session that dies first is
/// a failure.
async fn change_outcome(pool: &mut heapless::Vec<&'static mut [u8], 2>) -> upload::Outcome {
    match select(UPLOAD_RESULTS.receive(), UPLOAD_INTERRUPTS.wait()).await {
        Either::First(outcome) => outcome,
        Either::Second(()) => {
            reclaim_upload_pipeline(pool);
            upload::FAILED
        }
    }
}

/// Send a list, a buffer at a time, straight off the card.
///
/// The length comes with the first piece and goes out in the header, so a
/// list that stops part way is a failed request in the browser rather than a
/// short list. Returns false while nothing has been sent, which leaves the
/// caller to answer.
async fn send_shelf_list(
    what: Listing,
    socket: &mut TcpSocket<'_>,
    pool: &mut heapless::Vec<&'static mut [u8], 2>,
    browser_activity: &mut Option<Instant>,
) -> bool {
    let mut offset = 0u32;
    loop {
        // Between pieces too: a sleep can close the session while the
        // browser is taking its time over the last one.
        ensure_upload_session(browser_activity).await;
        let Some(buffer) = pool.pop() else {
            return offset > 0;
        };
        UPLOAD_BEGINS
            .send(UploadCommand::List {
                what,
                offset,
                buffer,
            })
            .await;
        let ShelfPiece { buffer, piece } =
            match select(SHELF_PIECES.receive(), UPLOAD_INTERRUPTS.wait()).await {
                Either::First(answer) => answer,
                Either::Second(()) => {
                    reclaim_upload_pipeline(pool);
                    return offset > 0;
                }
            };
        let sent = match piece {
            None => Err(offset > 0),
            Some(piece) => {
                let body = &buffer[..piece.len.min(buffer.len())];
                let head = if offset == 0 {
                    write_http_head(
                        socket,
                        "200 OK",
                        "text/plain; charset=utf-8",
                        piece.total as usize,
                    )
                    .await
                } else {
                    Ok(())
                };
                let wrote = match head {
                    Ok(()) => write_all(socket, body).await,
                    Err(error) => Err(error),
                };
                offset += body.len() as u32;
                // An empty piece before the end is a list that shrank, which
                // a browser learns from the length it was promised.
                if wrote.is_err() || body.is_empty() || offset >= piece.total {
                    Err(true)
                } else {
                    Ok(())
                }
            }
        };
        let _ = pool.push(buffer);
        if let Err(answered) = sent {
            return answered;
        }
    }
}

/// How often browser traffic moves the idle-sleep deadline. Well inside the
/// Wireless leash, and sparse enough that a streaming upload does not crowd
/// the power queue.
const BROWSER_ACTIVITY_EVERY: Duration = Duration::from_secs(30);

/// Count the browser's requests, and the bytes of a long upload, as activity.
/// A sync session has no button presses, so without this the idle timer cut
/// an upload off 600 s after the press that started the session.
fn note_browser_activity(last: &mut Option<Instant>) {
    let now = Instant::now();
    if last.is_some_and(|at| now.saturating_duration_since(at) < BROWSER_ACTIVITY_EVERY) {
        return;
    }
    // Preserve activity even when the bounded notification queue is full.
    let seq = crate::note_browser_power_activity();
    let _ = POWER_EVENTS.try_send(PowerEvent::BrowserActivity(seq));
    *last = Some(now);
}

/// How long a refused request may go on sending. This server takes one
/// connection at a time, so the next browser waits this long at most.
const REFUSED_BODY_LIMIT: Duration = Duration::from_secs(10);

/// Read `unread` bytes of a refused request's body and drop them. A browser
/// still sending when the socket goes away reports a reset connection, and
/// the page that explains the refusal is lost. `read` answers 0 at the end.
async fn discard_body(
    mut read: impl AsyncFnMut(&mut [u8]) -> usize,
    scratch: &mut [u8],
    mut unread: usize,
) {
    while unread > 0 {
        let window = unread.min(scratch.len());
        match read(&mut scratch[..window]).await {
            0 => break,
            len => unread -= len,
        }
    }
}

/// Hold off idle sleep once the request's first line is in and carries the
/// token. The flag stops a sleep that has not started, and the activity
/// cancels one that has.
fn admit_request(raw: &[u8], token: app_core::ShelfToken, activity: &mut Option<Instant>) -> bool {
    let admitted =
        captive::request_line_path(raw).is_some_and(|path| token.strip_path_prefix(path).is_some());
    if admitted {
        upload::UPLOAD_IN_FLIGHT.store(true, portable_atomic::Ordering::SeqCst);
        note_browser_activity(activity);
    }
    admitted
}

/// The writer exited on Sleep while this task may have been mid-pipeline:
/// pull every stale message out of the upload channels, take the loaned
/// buffers back into the pool, and drop the in-flight claim. Chunk sends
/// never block (a send is always preceded by acquiring one of the two
/// buffers, so at most one buffered chunk is ever queued), which is why
/// unblocking the two receive sides is enough to cancel the producer.
fn reclaim_upload_pipeline(pool: &mut heapless::Vec<&'static mut [u8], 2>) {
    crate::runtime_log!("upload: session interrupted; reclaiming pipeline");
    while let Ok(command) = UPLOAD_BEGINS.try_receive() {
        if let UploadCommand::List { buffer, .. } = command {
            let _ = pool.push(buffer);
        }
    }
    while let Ok(piece) = SHELF_PIECES.try_receive() {
        let _ = pool.push(piece.buffer);
    }
    while let Ok(chunk) = UPLOAD_CHUNKS.try_receive() {
        if let Some(buffer) = chunk.buffer {
            let _ = pool.push(buffer);
        }
    }
    while let Ok(buffer) = UPLOAD_RETURNS.try_receive() {
        let _ = pool.push(buffer);
    }
    while UPLOAD_RESULTS.try_receive().is_ok() {}
    upload::UPLOAD_IN_FLIGHT.store(false, portable_atomic::Ordering::SeqCst);
}

/// Streams one request body to the display task behind `command`. `Ok` when
/// the card write succeeded end to end. A session that dies underneath it is
/// a failure, and the next request starts a fresh one.
#[expect(clippy::too_many_arguments)] // Socket, request window, command, buffer pool, activity stamp, and hooks.
async fn stream_body(
    socket: &mut TcpSocket<'_>,
    request_buf: &[u8],
    leftover: core::ops::Range<usize>,
    content_length: usize,
    command: UploadCommand,
    pool: &mut heapless::Vec<&'static mut [u8], 2>,
    browser_activity: &mut Option<Instant>,
    hooks: WifiServerHooks,
) -> upload::Outcome {
    crate::runtime_log!("upload: {} bytes", content_length);
    upload::UPLOAD_IN_FLIGHT.store(true, portable_atomic::Ordering::SeqCst);
    UPLOAD_BEGINS.send(command).await;

    let mut leftover = &request_buf[leftover];
    if leftover.len() > content_length {
        leftover = &leftover[..content_length];
    }
    let mut remaining = content_length;
    let mut failed = false;
    while remaining > 0 && !failed {
        let buffer = match pool.pop() {
            Some(buffer) => buffer,
            None => match select(UPLOAD_RETURNS.receive(), UPLOAD_INTERRUPTS.wait()).await {
                Either::First(buffer) => buffer,
                Either::Second(()) => {
                    reclaim_upload_pipeline(pool);
                    return upload::FAILED;
                }
            },
        };
        let mut len = 0;
        if !leftover.is_empty() {
            let take = leftover.len().min(buffer.len());
            buffer[..take].copy_from_slice(&leftover[..take]);
            leftover = &leftover[take..];
            len = take;
        }
        while len < buffer.len() && len < remaining {
            let window = buffer.len().min(remaining);
            match select(
                socket.read(&mut buffer[len..window]),
                UPLOAD_INTERRUPTS.wait(),
            )
            .await
            {
                Either::First(Ok(0)) | Either::First(Err(_)) => {
                    failed = true;
                    break;
                }
                Either::First(Ok(read)) => len += read,
                // The writer is gone, so the bytes read so far describe a
                // book no one will finish: don't sit out a stalled client's
                // socket timeout for them. Dropping the read future is
                // cancel-safe; the buffer in hand goes straight back.
                Either::Second(()) => {
                    let _ = pool.push(buffer);
                    reclaim_upload_pipeline(pool);
                    return upload::FAILED;
                }
            }
        }
        remaining -= len.min(remaining);
        note_browser_activity(browser_activity);
        UPLOAD_CHUNKS
            .send(UploadChunk {
                buffer: Some(buffer),
                len,
                last: remaining == 0 && !failed,
                abort: failed,
            })
            .await;
    }
    if content_length == 0 {
        // Nothing will flow; tell the writer to finish an empty file.
        UPLOAD_CHUNKS
            .send(UploadChunk {
                buffer: None,
                len: 0,
                last: true,
                abort: true,
            })
            .await;
    }
    // Refill the pool for the next file.
    let result = change_outcome(pool).await;
    upload::UPLOAD_IN_FLIGHT.store(false, portable_atomic::Ordering::SeqCst);
    // Heap slack per upload: the join-time log plus this one bound the
    // radio buffering budget (AMPDU reorder buffers allocate under load).
    let (used, free) = (hooks.heap_stats)();
    crate::runtime_log!("upload: heap used={} free={}", used, free);
    while pool.len() < 2 {
        match UPLOAD_RETURNS.try_receive() {
            Ok(buffer) => {
                let _ = pool.push(buffer);
            }
            Err(_) => break,
        }
    }
    if failed {
        upload::FAILED
    } else {
        result
    }
}

// ------------------------------------------------------------------
// Onboarding portal
// ------------------------------------------------------------------

/// The credential form, served in three pieces so the nearby-network
/// `<option>` list (scanned once at portal start, HTML-escaped, held in a
/// loaned buffer) can sit between the static prefix and suffix.
const PORTAL_PAGE_PREFIX: &str = concat!(
    "<!doctype html><html><head>",
    "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
    "<title>CalendulaOS</title>",
    "<style>body{font-family:Georgia,serif;margin:2.5em auto;max-width:22em;",
    "padding:0 1em;color:#222}h1{font-size:1.25em;letter-spacing:.08em}",
    "label{display:block;margin:1em 0 .2em}",
    "input,select{width:100%;font-size:1.05em;padding:.5em;border:1px solid #999;",
    "border-radius:4px;box-sizing:border-box}",
    "button{margin-top:1.2em;font-size:1.05em;padding:.6em 1.6em;",
    "border:1px solid #222;background:#222;color:#fff;border-radius:4px}",
    "</style></head><body><h1>CalendulaOS</h1>",
    "<p>Connect this reader to your Wi-Fi network.</p>",
    "<form method=post action=/save>",
    "<label>Network</label><select name=ssid>",
);

const PORTAL_PAGE_SUFFIX: &str = concat!(
    "<option value=\"\">Other or hidden network</option></select>",
    "<label>Other network name</label><input name=ssid_custom maxlength=32>",
    "<label>Password</label><input name=pass type=password maxlength=64>",
    "<button>Save</button></form></body></html>",
);

const SAVED_PAGE: &str = concat!(
    "<!doctype html><html><head>",
    "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
    "<title>CalendulaOS</title>",
    "<style>body{font-family:Georgia,serif;margin:2.5em auto;max-width:22em;",
    "padding:0 1em;color:#222}h1{font-size:1.25em;letter-spacing:.08em}",
    "</style></head><body><h1>Saved</h1>",
    "<p>Back on the reader: press <i>done</i>, then run sync again to ",
    "connect to your network.</p></body></html>",
);

/// Serve the captive DHCP responder on UDP port 67.
/// `on_lease` runs each time a device is successfully sent its address.
pub async fn serve_captive_dhcp(
    stack: Stack<'static>,
    udp_buffers: SyncUdpBuffers,
    mut on_lease: impl AsyncFnMut(captive::DhcpLease),
) -> ! {
    let mut rx_meta = [PacketMetadata::EMPTY; 4];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut socket = UdpSocket::new(
        stack,
        &mut rx_meta,
        udp_buffers.rx,
        &mut tx_meta,
        udp_buffers.tx,
    );
    if socket.bind(DHCP_SERVER_PORT).is_err() {
        crate::runtime_log!("portal: dhcp bind failed");
        loop {
            core::future::pending::<()>().await;
        }
    }
    let mut server = captive::DhcpServer::new(PORTAL_IP);
    loop {
        let reply = socket
            .recv_from_with(|packet, _meta| {
                server.handle_reply(packet, Instant::now().as_secs(), udp_buffers.reply)
            })
            .await;
        if let Some(reply) = reply {
            let sent = socket
                .send_to(
                    &udp_buffers.reply[..reply.len],
                    (IpAddress::v4(255, 255, 255, 255), DHCP_CLIENT_PORT),
                )
                .await
                .is_ok();
            if sent {
                if let Some(lease) = reply.granted {
                    server.confirm_lease(lease);
                    on_lease(lease).await;
                }
            }
        }
    }
}

/// Serve the captive DNS catch-all responder on UDP port 53.
pub async fn serve_captive_dns(stack: Stack<'static>, udp_buffers: SyncUdpBuffers) -> ! {
    let mut rx_meta = [PacketMetadata::EMPTY; 4];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut socket = UdpSocket::new(
        stack,
        &mut rx_meta,
        udp_buffers.rx,
        &mut tx_meta,
        udp_buffers.tx,
    );
    if socket.bind(DNS_PORT).is_err() {
        crate::runtime_log!("portal: dns bind failed");
        loop {
            core::future::pending::<()>().await;
        }
    }
    loop {
        let reply = socket
            .recv_from_with(|query, meta| {
                captive::dns_answer(query, PORTAL_IP, udp_buffers.reply).map(|len| (len, meta))
            })
            .await;
        if let Some((answer_len, meta)) = reply {
            let _ = socket.send_to(&udp_buffers.reply[..answer_len], meta).await;
        }
    }
}

/// Serve the onboarding credential form on TCP port 80.
pub async fn serve_onboarding_http(stack: Stack<'static>, buffers: PortalHttpBuffers) -> ! {
    let PortalHttpBuffers {
        tcp_rx,
        tcp_tx,
        request_buf,
        network_options,
        network_options_len,
    } = buffers;
    let mut browser_activity = None;

    loop {
        let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
        socket.set_timeout(Some(Duration::from_secs(10)));
        if socket.accept(80).await.is_err() {
            continue;
        }

        let mut filled = 0;
        let saved = loop {
            if filled == request_buf.len() {
                break false;
            }
            let Ok(read) = socket.read(&mut request_buf[filled..]).await else {
                break false;
            };
            if read == 0 {
                break false;
            }
            filled += read;
            if let Some(request) = captive::parse_request(&request_buf[..filled]) {
                note_browser_activity(&mut browser_activity);
                break handle_portal_request(&request).await;
            }
        };

        if saved {
            let _ = write_http_page(&mut socket, SAVED_PAGE).await;
        } else {
            let _ = write_portal_page(&mut socket, &network_options[..network_options_len]).await;
        }
        socket.close();
        let _ = with_timeout(Duration::from_secs(2), socket.flush()).await;
    }
}

/// Routes one parsed request; true means credentials were captured and
/// the success page should answer.
async fn handle_portal_request(request: &captive::HttpRequest<'_>) -> bool {
    if request.method != "POST" || request.path != "/save" {
        return false;
    }
    let Some(credentials) = WifiCredentials::from_portal_form(request.body) else {
        return false;
    };
    crate::runtime_log!("portal: credentials captured for '{}'", credentials.ssid());
    let ssid = credentials.ssid_message();
    STORAGE_COMMANDS
        .send(StorageCommand::StoreWifiCredentials(credentials))
        .await;
    if !WIFI_STORAGE_RESULTS.receive().await {
        // The card refused or corrupted the write; answering with the form
        // again (not the success page) tells the user to retry.
        crate::runtime_log!("portal: credential storage failed");
        return false;
    }
    send_event(SyncEvent::CredentialsSaved(ssid));
    true
}

/// Append one HTML-escaped `<option value="...">...</option>` entry for `ssid`
/// into `out` at `*at`. Returns `false` and restores `*at` if the entry does
/// not fit, so `out[..*at]` always ends on a complete `</option>`.
pub fn push_network_option(out: &mut [u8], at: &mut usize, ssid: &str) -> bool {
    let option_start = *at;
    if !push_bytes(out, at, b"<option value=\"")
        || !push_html_escaped(out, at, ssid.as_bytes())
        || !push_bytes(out, at, b"\">")
        || !push_html_escaped(out, at, ssid.as_bytes())
        || !push_bytes(out, at, b"</option>")
    {
        *at = option_start;
        return false;
    }
    true
}

fn push_html_escaped(out: &mut [u8], at: &mut usize, value: &[u8]) -> bool {
    for byte in value.iter().copied() {
        let escaped: &[u8] = match byte {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'\"' => b"&quot;",
            b'\'' => b"&#39;",
            _ => core::slice::from_ref(&byte),
        };
        if !push_bytes(out, at, escaped) {
            return false;
        }
    }
    true
}

fn push_bytes(out: &mut [u8], at: &mut usize, value: &[u8]) -> bool {
    let Some(end) = at.checked_add(value.len()) else {
        return false;
    };
    if end > out.len() {
        return false;
    }
    out[*at..end].copy_from_slice(value);
    *at = end;
    true
}

/// The portal form with the scanned network options spliced between its
/// static prefix and suffix, under no-store so a stale list is never
/// resurrected from browser cache.
async fn write_portal_page(
    socket: &mut TcpSocket<'_>,
    options: &[u8],
) -> Result<(), embassy_net::tcp::Error> {
    write_all(
        socket,
        b"HTTP/1.1 200 OK\r\ncache-control: no-store\r\ncontent-type: text/html; charset=utf-8\r\nconnection: close\r\n\r\n",
    )
    .await?;
    write_all(socket, PORTAL_PAGE_PREFIX.as_bytes()).await?;
    write_all(socket, options).await?;
    write_all(socket, PORTAL_PAGE_SUFFIX.as_bytes()).await
}

/// Cache key for `/font-delete` tokens in `DeleteTokenCache`. `CUSTOM.FNT`
/// cannot collide with book deletions because `valid_short_name` only admits
/// `.EPU` aliases.
fn font_delete_key() -> upload::UploadName {
    upload::UploadName::try_from(proto::font_pack::FONT_PACK_FILE)
        .expect("CUSTOM.FNT fits in UploadName")
}

/// Accepts an existing 8.3 catalog open-name verbatim, and only a book's:
/// see `proto::upload::is_book_alias`. Deletion must not invent or mangle
/// names, nor reach a directory or any name of a kind the shelf does not
/// list.
pub fn valid_short_name(raw: &[u8]) -> Option<upload::UploadName> {
    if !proto::upload::is_book_alias(raw) {
        return None;
    }
    let mut name = upload::UploadName::new();
    for byte in raw.iter().copied() {
        let _ = name.push(byte as char);
    }
    Some(name)
}

async fn write_http_page(
    socket: &mut TcpSocket<'_>,
    body: &str,
) -> Result<(), embassy_net::tcp::Error> {
    write_http_response(socket, "200 OK", body).await
}

pub async fn write_http_response(
    socket: &mut TcpSocket<'_>,
    status: &str,
    body: &str,
) -> Result<(), embassy_net::tcp::Error> {
    write_http_response_with_type(socket, status, "text/html; charset=utf-8", body).await
}

pub async fn write_http_response_with_type(
    socket: &mut TcpSocket<'_>,
    status: &str,
    content_type: &str,
    body: &str,
) -> Result<(), embassy_net::tcp::Error> {
    write_http_head(socket, status, content_type, body.len()).await?;
    write_all(socket, body.as_bytes()).await
}

async fn write_http_head(
    socket: &mut TcpSocket<'_>,
    status: &str,
    content_type: &str,
    content_length: usize,
) -> Result<(), embassy_net::tcp::Error> {
    // Ten digits hold any `usize` on these boards.
    let mut length = [0u8; 10];
    let mut at = length.len();
    let mut value = content_length;
    loop {
        at -= 1;
        length[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    write_all(socket, b"HTTP/1.1 ").await?;
    write_all(socket, status.as_bytes()).await?;
    write_all(socket, b"\r\ncache-control: no-store\r\ncontent-type: ").await?;
    write_all(socket, content_type.as_bytes()).await?;
    write_all(socket, b"\r\ncontent-length: ").await?;
    write_all(socket, &length[at..]).await?;
    write_all(socket, b"\r\nconnection: close\r\n\r\n").await
}

async fn write_all(
    socket: &mut TcpSocket<'_>,
    mut data: &[u8],
) -> Result<(), embassy_net::tcp::Error> {
    while !data.is_empty() {
        let written = socket.write(data).await?;
        if written == 0 {
            return Err(embassy_net::tcp::Error::ConnectionReset);
        }
        data = &data[written..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_hotspot_udp_buffers_sizes_slices_and_rejects_short_scratch() {
        let short: &'static mut [u8] =
            std::boxed::Box::leak(std::vec![0u8; HOTSPOT_UDP_BUFFER_BYTES - 1].into_boxed_slice());
        assert!(split_hotspot_udp_buffers(short).is_none());

        let scratch: &'static mut [u8] =
            std::boxed::Box::leak(std::vec![0u8; 4096].into_boxed_slice());
        let (dhcp, dns) = split_hotspot_udp_buffers(scratch).expect("4096 B holds hotspot UDP");
        assert_eq!(dhcp.rx.len(), HOTSPOT_DHCP_UDP_BUF_LEN);
        assert_eq!(dhcp.tx.len(), HOTSPOT_DHCP_UDP_BUF_LEN);
        assert_eq!(dhcp.reply.len(), captive::DHCP_REPLY_LEN);
        assert_eq!(dns.reply.len(), DNS_ANSWER_LEN);
        assert_eq!(dns.rx.len(), 694);
        assert_eq!(dns.tx.len(), 694);
    }

    #[test]
    fn an_interrupted_list_gives_its_buffer_back() {
        let _global_guard = crate::channels::test_global_lock();
        let buffer =
            || -> &'static mut [u8] { std::boxed::Box::leak(std::boxed::Box::new([0; 4])) };
        let mut pool = heapless::Vec::new();
        // One read not yet picked up by the card's owner, one answered but
        // not yet sent to the browser.
        let asked = UploadCommand::List {
            what: Listing::Books,
            offset: 0,
            buffer: buffer(),
        };
        assert!(UPLOAD_BEGINS.try_send(asked).is_ok());
        let answered = ShelfPiece {
            buffer: buffer(),
            piece: None,
        };
        assert!(SHELF_PIECES.try_send(answered).is_ok());
        reclaim_upload_pipeline(&mut pool);
        assert_eq!(pool.len(), 2);
        assert!(UPLOAD_BEGINS.try_receive().is_err());
        assert!(SHELF_PIECES.try_receive().is_err());
    }

    #[test]
    fn valid_short_name_accepts_book_alias_and_rejects_directories() {
        assert_eq!(
            valid_short_name(b"BOOK01.EPU").as_deref(),
            Some("BOOK01.EPU")
        );
        assert_eq!(valid_short_name(b"README.TXT"), None);
        assert_eq!(valid_short_name(b"BOOKS"), None);
        assert_eq!(valid_short_name(b""), None);
    }

    #[test]
    fn push_network_option_escapes_html_and_rolls_back_on_overflow() {
        let mut buf = [0u8; 128];
        let mut at = 0;
        assert!(push_network_option(&mut buf, &mut at, "A&B<\"'>"));
        assert_eq!(
            &buf[..at],
            b"<option value=\"A&amp;B&lt;&quot;&#39;&gt;\">A&amp;B&lt;&quot;&#39;&gt;</option>"
        );
        let saved_at = at;
        // Too small for a second full option: must roll back cleanly.
        let mut small = [0u8; 90];
        small[..at].copy_from_slice(&buf[..at]);
        assert!(!push_network_option(&mut small, &mut at, "SecondNet"));
        assert_eq!(at, saved_at);
    }

    #[test]
    fn mint_portal_psk_uses_rejection_sampling_over_alphabet() {
        // Feed values >= PSK_ALPHABET.len() mixed with valid indexes.
        let mut state = 0x3F3F_3F00u32;
        let psk = mint_portal_psk(|| {
            let out = state;
            state = state.wrapping_add(0x0102_0304);
            out
        });
        assert_eq!(psk.as_str().len(), app_core::PortalPsk::LEN);
        for b in psk.as_str().bytes() {
            assert!(PSK_ALPHABET.contains(&b));
        }
    }

    #[test]
    fn only_a_first_line_with_the_token_cancels_a_sleep_in_progress() {
        use app_core::SleepTrigger;

        let _guard = crate::channels::test_global_lock();
        let token = app_core::ShelfToken::new(*b"k7mfqx").unwrap();
        let before = crate::power_activity_snapshot();
        let mut activity = None;
        for refused in [
            &b"GET /k7mfqx/list HTTP/1.1"[..],
            b"GET /list HTTP/1.1\r\n",
            b"GET /k7mfqz/list HTTP/1.1\r\nHost: reader\r\n\r\n",
        ] {
            assert!(!admit_request(refused, token, &mut activity));
            assert!(activity.is_none());
        }
        assert!(!upload::UPLOAD_IN_FLIGHT.load(portable_atomic::Ordering::SeqCst));

        // The headers are still on their way.
        let first_line = b"GET /k7mfqx/list HTTP/1.1\r\nHost: rea";
        assert!(admit_request(first_line, token, &mut activity));
        assert!(upload::UPLOAD_IN_FLIGHT.load(portable_atomic::Ordering::SeqCst));
        assert!(before
            .cancellation_since(crate::power_activity_snapshot(), SleepTrigger::Idle)
            .is_some());
        upload::UPLOAD_IN_FLIGHT.store(false, portable_atomic::Ordering::SeqCst);
        while POWER_EVENTS.try_receive().is_ok() {}
    }

    #[test]
    fn a_refused_body_is_read_to_its_end_and_no_further() {
        // A client with `left` bytes to send, which then hangs up.
        let discard = |mut left: usize, unread| {
            let read = async |buf: &mut [u8]| {
                let len = left.min(buf.len()).min(7);
                left -= len;
                len
            };
            embassy_futures::block_on(discard_body(read, &mut [0; 16], unread));
            left
        };
        assert_eq!(discard(1000, 1000), 0);
        assert_eq!(discard(1000, 900), 100);
        assert_eq!(discard(1000, 0), 1000);
        assert_eq!(discard(100, 1000), 0);
    }

    #[test]
    fn mint_shelf_token_draws_only_from_its_alphabet() {
        let mut state = 0x3F3F_3F00u32;
        let token = mint_shelf_token(|| {
            let out = state;
            state = state.wrapping_add(0x0102_0304);
            out
        });
        assert_eq!(token.as_str().len(), app_core::ShelfToken::LEN);
        for byte in token.as_str().bytes() {
            assert!(app_core::SHELF_TOKEN_ALPHABET.contains(&byte));
        }
    }

    #[test]
    fn firmware_answer_reports_failures_and_uncertain_arm() {
        use upload::Outcome;
        use FirmwareAnswer::{Discard, Install};
        use FirmwareAnswerEffect::{Failed, None, RestartForFirmware};
        for (answer, outcome, expected) in [
            (Install, Outcome::Done, RestartForFirmware),
            (
                Install,
                Outcome::Pending("later"),
                Failed(SyncError::Storage),
            ),
            (Install, Outcome::Failed("card"), Failed(SyncError::Storage)),
            (
                Install,
                Outcome::Uncertain,
                Failed(SyncError::FirmwareUncertain),
            ),
            (Discard, Outcome::Done, None),
            (
                Discard,
                Outcome::Pending("later"),
                Failed(SyncError::Storage),
            ),
            (Discard, Outcome::Failed("card"), Failed(SyncError::Storage)),
            (Discard, Outcome::Uncertain, Failed(SyncError::Storage)),
        ] {
            assert_eq!(
                firmware_answer_effect(answer, outcome),
                expected,
                "{answer:?} / {outcome:?}"
            );
        }
        assert_eq!(exit_blocked_error(false), SyncError::Storage);
        assert_eq!(exit_blocked_error(true), SyncError::FirmwareArmed);
    }

    #[test]
    fn every_request_the_page_makes_carries_the_token() {
        // A route the page asks for at the root would be refused.
        for bare in ["fetch('/", "'POST','/", "fetch(path"] {
            assert!(!UPLOAD_PAGE.contains(bare), "{bare}");
        }
        for made in [
            "fetch(base+path)",
            "read('/list')",
            "read('/fonts')",
            "base+'/delete?name='",
            "base+'/font-delete?token='",
            "'POST',base+(pack?'/font':firmware?'/firmware':'/upload')+'?name='",
        ] {
            assert!(UPLOAD_PAGE.contains(made), "{made}");
        }
    }

    #[test]
    fn stranger_responses_isolate_clients_and_wait_for_delivery() {
        let check = b"GET /hotspot-detect.html HTTP/1.0\r\nUser-Agent: CaptiveNetworkSupport-481 wispr\r\n\r\n";
        let sheet =
            b"GET /hotspot-detect.html HTTP/1.1\r\nUser-Agent: Mozilla/5.0 (iPhone)\r\n\r\n";
        let phone_a = [192, 168, 4, 2];
        let phone_b = [192, 168, 4, 3];
        let sign_in = core::cell::RefCell::new(captive::SignInCheck::new());
        let direct = Strangers::Direct(&sign_in);

        assert_eq!(
            plan_stranger_response(Strangers::Refuse, Some(phone_a), check),
            ("404 Not Found", REFUSED_PAGE, None)
        );
        assert_eq!(
            plan_stranger_response(direct, None, check),
            ("200 OK", JOINED_PAGE, None)
        );

        assert_eq!(
            plan_stranger_response(direct, Some(phone_a), check),
            ("200 OK", JOINED_PAGE, None)
        );
        let (status, page, pending_a) = plan_stranger_response(direct, Some(phone_a), sheet);
        assert_eq!((status, page), ("200 OK", JOINED_PAGE));
        let (ip_a, gen_a) = pending_a.expect("expected SheetNote token for phone A");
        assert_eq!(ip_a, phone_a);
        // Simulate failed write/flush or reset with unacknowledged bytes queued.
        assert!(!note_delivery_confirmed(true, true, 1));
        assert!(!note_delivery_confirmed(false, true, 0));
        assert!(!note_delivery_confirmed(true, false, 0));
        assert!(note_delivery_confirmed(true, true, 0));
        assert_eq!(
            plan_stranger_response(direct, Some(phone_a), check),
            ("200 OK", JOINED_PAGE, None)
        );

        // Retry succeeds: phone A now receives online success, phone B does not.
        sign_in.borrow_mut().record_note_delivered(ip_a, gen_a);
        assert_eq!(
            plan_stranger_response(direct, Some(phone_a), check),
            ("200 OK", captive::APPLE_ONLINE_PAGE, None)
        );
        assert_eq!(
            plan_stranger_response(direct, Some(phone_b), check),
            ("200 OK", JOINED_PAGE, None)
        );
        let (_, _, pending_b) = plan_stranger_response(direct, Some(phone_b), sheet);
        let (ip_b, gen_b) = pending_b.expect("expected SheetNote token for phone B");
        assert_eq!(ip_b, phone_b);
        sign_in.borrow_mut().record_note_delivered(ip_b, gen_b);
        assert_eq!(
            plan_stranger_response(direct, Some(phone_b), check),
            ("200 OK", captive::APPLE_ONLINE_PAGE, None)
        );

        // Reassigning phone A's IP resets only phone A's state.
        sign_in.borrow_mut().reset_peer(phone_a);
        assert_eq!(
            plan_stranger_response(direct, Some(phone_a), check),
            ("200 OK", JOINED_PAGE, None)
        );
        assert_eq!(
            plan_stranger_response(direct, Some(phone_b), check),
            ("200 OK", captive::APPLE_ONLINE_PAGE, None)
        );
    }

    #[test]
    fn hotspot_shelf_excludes_wifi_setup_form() {
        let _guard = crate::channels::test_global_lock();
        assert!(!UPLOAD_PAGE.contains("/save"));
        let save_request = b"POST /save HTTP/1.1\r\nHost: 192.168.4.1\r\n\r\n";
        let sign_in = core::cell::RefCell::new(captive::SignInCheck::new());
        assert_eq!(
            plan_stranger_response(
                Strangers::Direct(&sign_in),
                Some([192, 168, 4, 2]),
                save_request
            ),
            ("200 OK", JOINED_PAGE, None)
        );
        let token = app_core::ShelfToken::new(*b"k7mfqx").unwrap();
        let mut activity = None;
        assert!(!admit_request(save_request, token, &mut activity));
        assert!(activity.is_none());
    }

    #[test]
    fn font_delete_token_key_is_disjoint_from_books_and_deduplicates_retries() {
        let key = font_delete_key();
        assert_eq!(valid_short_name(key.as_bytes()), None);

        let mut cache = proto::upload::DeleteTokenCache::new();
        let token = 42u32;
        assert!(!cache.is_duplicate(&key, false, token, 100));
        cache
            .record_success(
                key.clone(),
                false,
                token,
                100,
                proto::upload::DELETE_TOKEN_RETENTION_MS,
            )
            .expect("record font delete");
        assert!(cache.is_duplicate(&key, false, token, 100 + 1_000));
        assert!(!cache.is_duplicate(&key, false, token + 1, 100 + 1_000));
        let book = valid_short_name(b"BOOK01.EPU").expect("book alias");
        assert!(!cache.is_duplicate(&book, false, token, 100 + 1_000));
    }
}
