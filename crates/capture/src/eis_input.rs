//! Portal EIS sender. Only resumed devices on the first seat are eligible.
use crate::{frame_slot::monotonic_now_ns, portal_dbus::PortalError};
use reis::{
    Interface, PendingRequestResult, ei,
    tokio::{EiEventStream, ei_handshake},
};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    future::poll_fn,
    os::{
        fd::OwnedFd,
        unix::{fs::FileExt, net::UnixStream},
    },
    pin::Pin,
};
use zbus::export::futures_core::Stream;

type Result<T> = std::result::Result<T, PortalError>;
fn unsupported() -> PortalError {
    PortalError::Other("Input is not representable by the EIS keymap".into())
}

const SHIFT: i32 = 0xffe1;
fn keysym(name: &str) -> Option<i32> {
    if let [b] = name.as_bytes()
        && b.is_ascii_alphanumeric()
    {
        return Some((*b).into());
    }
    if let Some(n) = name.strip_prefix('F').and_then(|n| n.parse::<i32>().ok())
        && (1..=12).contains(&n)
    {
        return Some(0xffbd + n);
    }
    Some(match name {
        "Shift_L" => SHIFT,
        "Shift_R" => 0xffe2,
        "Control_L" => 0xffe3,
        "Control_R" => 0xffe4,
        "Alt_L" => 0xffe9,
        "Alt_R" => 0xffea,
        "Super_L" => 0xffeb,
        "Super_R" => 0xffec,
        "ISO_Left_Tab" => 0xfe20,
        "BackSpace" => 0xff08,
        "Tab" => 0xff09,
        "Return" => 0xff0d,
        "Escape" => 0xff1b,
        "Home" => 0xff50,
        "Left" => 0xff51,
        "Up" => 0xff52,
        "Right" => 0xff53,
        "Down" => 0xff54,
        "Prior" | "Page_Up" => 0xff55,
        "Next" | "Page_Down" => 0xff56,
        "End" => 0xff57,
        "Delete" => 0xffff,
        "space" => 32,
        "exclam" => 33,
        "quotedbl" => 34,
        "numbersign" => 35,
        "dollar" => 36,
        "percent" => 37,
        "ampersand" => 38,
        "apostrophe" => 39,
        "parenleft" => 40,
        "parenright" => 41,
        "asterisk" => 42,
        "plus" => 43,
        "comma" => 44,
        "minus" => 45,
        "period" => 46,
        "slash" => 47,
        "colon" => 58,
        "semicolon" => 59,
        "less" => 60,
        "equal" => 61,
        "greater" => 62,
        "question" => 63,
        "at" => 64,
        "bracketleft" => 91,
        "backslash" => 92,
        "bracketright" => 93,
        "asciicircum" => 94,
        "underscore" => 95,
        "grave" => 96,
        "braceleft" => 123,
        "bar" => 124,
        "braceright" => 125,
        "asciitilde" => 126,
        _ => return None,
    })
}

#[derive(Default)]
struct Keymap(HashMap<i32, (u32, bool)>);
impl Keymap {
    fn read(fd: OwnedFd, size: u32) -> Result<Self> {
        if !(1..=1024 * 1024).contains(&size) {
            return Err(unsupported());
        }
        let mut bytes = vec![0; size as usize];
        File::from(fd)
            .read_exact_at(&mut bytes, 0)
            .map_err(|_| unsupported())?;
        Self::parse(std::str::from_utf8(&bytes).map_err(|_| unsupported())?)
    }

    // The wire format is a compiled XKB map. Resolve physical codes by name,
    // then only the first group's base and Shift levels. Never assume QWERTY.
    fn parse(source: &str) -> Result<Self> {
        let (_, source) = source.split_once("xkb_keycodes").ok_or_else(unsupported)?;
        let (codes, source) = source.split_once('}').ok_or_else(unsupported)?;
        let mut physical = HashMap::new();
        for line in codes.split(';') {
            let Some((lhs, rhs)) = line.split_once('=') else {
                continue;
            };
            let Some((_, name)) = lhs.split_once('<') else {
                continue;
            };
            if let Ok(code @ 9..=255) = rhs.trim().parse::<u32>() {
                physical.insert(name.trim_end(), code - 8);
            }
        }
        let (_, symbols) = source.split_once("xkb_symbols").ok_or_else(unsupported)?;
        let mut map = Self::default();
        for block in symbols.split('}') {
            let Some((head, body)) = block.rsplit_once('{') else {
                continue;
            };
            let Some((prefix, name)) = head.rsplit_once('<') else {
                continue;
            };
            if prefix.split_whitespace().next_back() != Some("key") {
                continue;
            }
            let Some(&code) = physical.get(name.trim()) else {
                continue;
            };
            let body = body.trim();
            let levels = if body.starts_with('[') {
                body
            } else {
                let Some((_, tail)) = body.split_once("symbols") else {
                    continue;
                };
                let Some((group, levels)) = tail.split_once('=') else {
                    continue;
                };
                if !matches!(group.trim(), "[1]" | "[Group1]") {
                    continue;
                }
                levels.trim()
            };
            let Some((levels, _)) = levels.strip_prefix('[').and_then(|v| v.split_once(']')) else {
                continue;
            };
            for (i, name) in levels.split(',').take(2).enumerate() {
                if let Some(sym) = keysym(name.trim()) {
                    let entry = map.0.entry(sym).or_insert((code, i == 1));
                    if entry.1 && i == 0 {
                        *entry = (code, false)
                    }
                }
            }
        }
        if map.0.is_empty() {
            return Err(unsupported());
        }
        Ok(map)
    }
    fn chord(&self, syms: &[i32]) -> Result<Vec<u32>> {
        let mut codes = Vec::new();
        for sym in syms {
            let &(code, shift) = self.0.get(sym).ok_or_else(unsupported)?;
            if shift && !syms.iter().any(|s| matches!(*s, SHIFT | 0xffe2)) {
                let &(shift_code, false) = self.0.get(&SHIFT).ok_or_else(unsupported)? else {
                    return Err(unsupported());
                };
                if !codes.contains(&shift_code) {
                    codes.push(shift_code)
                }
            }
            if !codes.contains(&code) {
                codes.push(code)
            }
        }
        Ok(codes)
    }
}

#[derive(Clone, Copy)]
struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}
#[derive(Default)]
struct Device {
    regions: Vec<Region>,
    interfaces: Vec<reis::Object>,
    map: Option<Keymap>,
    active: bool,
    done: bool,
    group: u32,
}
impl Device {
    fn interface<T: ei::Interface>(&self) -> Option<T> {
        self.interfaces
            .iter()
            .find(|o| o.interface() == T::NAME)?
            .clone()
            .downcast()
    }
}
pub(crate) struct EisClient {
    ctx: ei::Context,
    events: EiEventStream,
    serial: u32,
    seat: Option<ei::Seat>,
    mask: u64,
    wants_text: bool,
    devices: HashMap<ei::Device, Device>,
    size: (u32, u32),
    held_buttons: BTreeSet<u32>,
    sequence: u32,
}
impl EisClient {
    pub async fn connect(fd: OwnedFd, width: u32, height: u32) -> Result<Self> {
        let ctx = ei::Context::new(UnixStream::from(fd)).map_err(|_| PortalError::Closed)?;
        let mut events = EiEventStream::new(ctx.clone()).map_err(|_| PortalError::Closed)?;
        let resp = ei_handshake(&mut events, "wisp", ei::handshake::ContextType::Sender)
            .await
            .map_err(|_| PortalError::Closed)?;
        let mut client = Self {
            ctx,
            events,
            serial: resp.serial,
            seat: None,
            mask: 0,
            wants_text: false,
            devices: HashMap::new(),
            size: (width, height),
            held_buttons: BTreeSet::new(),
            sequence: 0,
        };
        while client.pointer().is_err()
            || client.interface::<ei::Button>().is_err()
            || client.interface::<ei::Scroll>().is_err()
            || client.keyboard().is_err()
            || (client.wants_text && !client.supports_unicode_text())
        {
            client.dispatch().await?;
        }
        Ok(client)
    }
    fn flush(&self) -> Result<()> {
        self.ctx.flush().map_err(|_| PortalError::Closed)
    }
    pub async fn dispatch(&mut self) -> Result<()> {
        use ei::{
            Event::*, connection::Event as C, device::Event as D, keyboard::Event as K,
            seat::Event as S,
        };
        let Some(Ok(PendingRequestResult::Request(event))) =
            poll_fn(|cx| Pin::new(&mut self.events).poll_next(cx)).await
        else {
            return Err(PortalError::Closed);
        };
        match event {
            Connection(_, C::Ping { ping }) => ping.done(0),
            Connection(_, C::Disconnected { .. }) => return Err(PortalError::Closed),
            Connection(_, C::Seat { seat }) if self.seat.is_none() => self.seat = Some(seat),
            Seat(seat, e) if self.seat.as_ref() == Some(&seat) => match e {
                S::Capability { mask, interface }
                    if matches!(
                        interface.as_str(),
                        "ei_pointer_absolute"
                            | "ei_button"
                            | "ei_scroll"
                            | "ei_keyboard"
                            | "ei_text"
                    ) =>
                {
                    self.mask |= mask;
                    self.wants_text |= interface == "ei_text";
                }
                S::Done => seat.bind(self.mask),
                S::Device { device } => {
                    self.devices.insert(device, Default::default());
                }
                S::Destroyed { .. } => return Err(PortalError::Closed),
                _ => {}
            },
            Device(id, e) => {
                let d = self.devices.get_mut(&id).ok_or(PortalError::Closed)?;
                match e {
                    D::Region {
                        offset_x,
                        offset_y,
                        width,
                        hight,
                        ..
                    } if width > 0 && hight > 0 => d.regions.push(Region {
                        x: offset_x,
                        y: offset_y,
                        width,
                        height: hight,
                    }),
                    D::Interface { object } => d.interfaces.push(object),
                    D::Done if !d.done => {
                        d.done = true;
                        if id.version() >= 3 {
                            id.ready();
                        }
                    }
                    D::Resumed { serial } if d.done && !d.active => {
                        self.serial = serial;
                        id.start_emulating(serial, self.sequence);
                        self.sequence = self.sequence.wrapping_add(1);
                        d.active = true;
                    }
                    D::Paused { serial } | D::Destroyed { serial } => {
                        self.serial = serial;
                        d.active = false;
                        return Err(PortalError::Closed);
                    }
                    _ => {}
                }
            }
            Keyboard(k, e) => {
                let d = self
                    .devices
                    .values_mut()
                    .find(|d| d.interface::<ei::Keyboard>().as_ref() == Some(&k))
                    .ok_or(PortalError::Closed)?;
                match e {
                    K::Keymap {
                        keymap_type: ei::keyboard::KeymapType::Xkb,
                        size,
                        keymap,
                    } => d.map = Some(Keymap::read(keymap, size)?),
                    K::Modifiers { serial, group, .. } => {
                        self.serial = serial;
                        d.group = group;
                    }
                    _ => return Err(PortalError::Closed),
                }
            }
            Button(..) | Scroll(..) | PointerAbsolute(..) | Text(..) => {
                return Err(PortalError::Closed);
            }
            _ => {}
        }
        self.flush()
    }
    fn interface<T: ei::Interface>(&self) -> Result<(&ei::Device, T)> {
        self.devices
            .iter()
            .filter(|(_, d)| d.active)
            .filter_map(|(id, d)| Some((id, d.interface()?)))
            .min_by_key(|(id, _)| id.as_object().id())
            .ok_or(PortalError::DevicesMissing)
    }
    fn keyboard(&self) -> Result<(&ei::Device, ei::Keyboard, &Keymap)> {
        let (id, k) = self.interface()?;
        let d = &self.devices[id];
        if d.group != 0 {
            return Err(unsupported());
        }
        Ok((id, k, d.map.as_ref().ok_or_else(unsupported)?))
    }
    pub fn supports_unicode_text(&self) -> bool {
        self.interface::<ei::Text>().is_ok()
    }
    fn pointer(&self) -> Result<(&ei::Device, ei::PointerAbsolute, Region)> {
        let (id, p) = self.interface()?;
        let (width, height) = self.size;
        let r = match self.devices[id].regions.as_slice() {
            [] if width > 0 && height > 0 => Region {
                x: 0,
                y: 0,
                width,
                height,
            },
            [r] => *r,
            regions => {
                let mut matching = regions.iter().filter(|r| (r.width, r.height) == self.size);
                let r = *matching.next().ok_or(PortalError::DevicesMissing)?;
                if matching.next().is_some() {
                    return Err(PortalError::DevicesMissing);
                }
                r
            }
        };
        Ok((id, p, r))
    }
    fn frame(&self, id: &ei::Device) {
        id.frame(self.serial, monotonic_now_ns() / 1000)
    }
    pub fn motion(&self, x: u32, y: u32) -> Result<()> {
        if x >= 1000 || y >= 1000 {
            return Err(PortalError::Other("invalid motion coordinates".into()));
        }
        let (id, p, r) = self.pointer()?;
        let scale =
            |offset: u32, v: u32, size: u32| offset as f32 + (v as f32 + 0.5) * size as f32 / 1000.;
        p.motion_absolute(scale(r.x, x, r.width), scale(r.y, y, r.height));
        self.frame(id);
        self.flush()
    }
    pub fn button(&mut self, code: u32, down: bool) -> Result<()> {
        use ei::button::ButtonState::*;
        if down == self.held_buttons.contains(&code) {
            return Ok(());
        }
        let (id, b) = self.interface::<ei::Button>()?;
        b.button(code, if down { Press } else { Released });
        self.frame(id);
        if down {
            self.held_buttons.insert(code);
        } else {
            self.held_buttons.remove(&code);
        }
        self.flush()
    }
    pub fn release_all_buttons(&mut self) -> Result<()> {
        let mut result = Ok(());
        for code in self.held_buttons.clone() {
            result = result.and(self.button(code, false))
        }
        result
    }
    pub fn scroll(&self, steps: i32) -> Result<()> {
        let (id, s) = self.interface::<ei::Scroll>()?;
        s.scroll_discrete(
            0,
            steps
                .checked_mul(120)
                .ok_or_else(|| PortalError::Other("invalid scroll distance".into()))?,
        );
        self.frame(id);
        self.flush()
    }
    fn chord(&self, id: &ei::Device, k: &ei::Keyboard, codes: &[u32]) -> Result<()> {
        use ei::keyboard::KeyState::*;
        for &code in codes {
            k.key(code, Press);
            self.frame(id)
        }
        for &code in codes.iter().rev() {
            k.key(code, Released);
            self.frame(id)
        }
        self.flush()
    }
    pub fn keys(&self, keys: &[i32]) -> Result<()> {
        let (id, k, map) = self.keyboard()?;
        self.chord(id, &k, &map.chord(keys)?)
    }
    pub async fn text(&self, text: &str, mut may_type: impl FnMut() -> bool) -> Result<()> {
        if text.contains('\0') {
            return Err(unsupported());
        }
        if let Ok((id, t)) = self.interface::<ei::Text>() {
            let mut rest = text;
            while !rest.is_empty() {
                if !may_type() {
                    return Err(PortalError::Closed);
                }
                let (chunk, tail) = rest.split_at(rest.floor_char_boundary(254));
                t.utf8(chunk);
                self.frame(id);
                self.flush()?;
                rest = tail;
                tokio::task::yield_now().await;
            }
        } else {
            let (id, k, map) = self.keyboard()?;
            // Only printable ASCII code points equal their XKB keysyms.
            // For example, U+FF09 would otherwise be interpreted as Tab.
            if !text.bytes().all(|c| matches!(c, 32..=126)) {
                return Err(unsupported());
            }
            let plan = text
                .chars()
                .map(|c| map.chord(&[c as i32]))
                .collect::<Result<Vec<_>>>()?;
            for codes in plan {
                if !may_type() {
                    return Err(PortalError::Closed);
                }
                self.chord(id, &k, &codes)?;
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }
}
impl Drop for EisClient {
    fn drop(&mut self) {
        let _ = self.release_all_buttons();
        for (id, d) in &self.devices {
            if d.active {
                id.stop_emulating(self.serial)
            }
        }
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reis::{eis, handshake::EisHandshaker};
    use std::{io::Write, os::fd::AsFd, time::Duration};
    use tokio::io::unix::AsyncFd;

    // A deliberately non-US assignment catches hardcoded evdev fallbacks.
    const MAP: &str = r#"xkb_keymap {
        xkb_keycodes "mock" { <AC01> = 46; <LFSH> = 50; <LCTL> = 37; <TAB> = 23; <FK01> = 67; };
        xkb_symbols "mock" {
            key <AC01> { [ a, A ] };
            key <LFSH> { [ Shift_L ] };
            key <LCTL> { [ Control_L ] };
            key <TAB> { [ Tab, ISO_Left_Tab ] };
            key <FK01> { type= "CTRL+ALT", symbols[1]= [ F1, F1, XF86Switch_VT_1 ] };
        };
    };"#;

    #[test]
    fn only_negotiated_levels_are_typeable() {
        let map = Keymap::parse(MAP).unwrap();
        assert_eq!(map.chord(&[SHIFT, 0xfe20]).unwrap(), [42, 15]);
        assert_eq!(map.chord(&[0xffbe]).unwrap(), [59]);
        assert!(map.chord(&[0xffbf]).is_err());
        assert!(Keymap::parse("xkb_keymap {}").is_err());
        assert!(Keymap::read(File::open("/dev/null").unwrap().into(), 1024 * 1024 + 1).is_err());
    }

    async fn request(server: &AsyncFd<eis::Context>) -> eis::Request {
        loop {
            if let Some(request) = server.get_ref().pending_request() {
                let PendingRequestResult::Request(request) = request else {
                    panic!("invalid EIS request")
                };
                return request;
            }
            let mut ready = server.readable().await.unwrap();
            server.get_ref().read().unwrap();
            ready.clear_ready();
        }
    }

    async fn advertise(server: &AsyncFd<eis::Context>, unicode: bool) {
        let ctx = server.get_ref();
        let mut handshake = EisHandshaker::new(ctx, 1);
        let response = loop {
            if let Some(response) = handshake.handle_request(request(server).await).unwrap() {
                break response;
            }
        };
        assert_eq!(response.name.as_deref(), Some("wisp"));
        assert_eq!(response.context_type, eis::handshake::ContextType::Sender);
        let seat = response.connection.seat(1);
        for (i, name) in [
            "ei_pointer_absolute",
            "ei_button",
            "ei_scroll",
            "ei_keyboard",
            "ei_text",
        ]
        .iter()
        .take(if unicode { 5 } else { 4 })
        .enumerate()
        {
            seat.capability(1 << i, name);
        }
        seat.capability(32, "ei_touchscreen");
        seat.done();
        ctx.flush().unwrap();
        let eis::Request::Seat(_, eis::seat::Request::Bind { capabilities }) =
            request(server).await
        else {
            panic!("expected bind")
        };
        assert_eq!(capabilities, if unicode { 31 } else { 15 });
        let pointer = seat.device(3);
        pointer.device_type(eis::device::DeviceType::Virtual);
        pointer.region(100, 200, 2000, 1000, 1.);
        pointer.interface::<eis::PointerAbsolute>(1);
        pointer.interface::<eis::Button>(1);
        pointer.interface::<eis::Scroll>(1);
        pointer.done();
        let keyboard = seat.device(3);
        keyboard.device_type(eis::device::DeviceType::Virtual);
        let k = keyboard.interface::<eis::Keyboard>(1);
        let mut file = File::from(
            rustix::fs::memfd_create("mock-map", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
        );
        file.write_all(MAP.as_bytes()).unwrap();
        k.keymap(
            eis::keyboard::KeymapType::Xkb,
            MAP.len() as u32,
            file.as_fd(),
        );
        keyboard.done();
        let text = unicode.then(|| {
            let d = seat.device(3);
            d.device_type(eis::device::DeviceType::Virtual);
            d.interface::<eis::Text>(1);
            d.done();
            d
        });
        ctx.flush().unwrap();
        for (i, device) in [pointer, keyboard].into_iter().chain(text).enumerate() {
            assert!(
                matches!(request(server).await,eis::Request::Device(d,eis::device::Request::Ready) if d==device)
            );
            device.resumed(10 + i as u32);
        }
        ctx.flush().unwrap();
    }

    #[derive(Debug, PartialEq)]
    enum Action {
        Start(u32, u32),
        Stop,
        Motion(f32, f32),
        Button(u32, u32),
        Wheel(i32, i32),
        Key(u32, u32),
        Text(String),
    }
    async fn exercise(unicode: bool) -> Vec<Action> {
        use eis::{Request as R, device::Request as D};
        let (a, b) = UnixStream::pair().unwrap();
        let context = eis::Context::new(b).unwrap();
        // SAFETY: reis owns this nonblocking socket for the context's lifetime
        // and never replaces it. The test only borrows the registered context.
        let server = unsafe { AsyncFd::register(context) }.unwrap();
        let (client, ()) = tokio::join!(
            EisClient::connect(a.into(), 2000, 1000),
            advertise(&server, unicode)
        );
        let mut client = client.unwrap();
        assert_eq!(client.supports_unicode_text(), unicode);
        if unicode {
            assert!(client.text("a\0b", || true).await.is_err());
            client
                .text(&format!("{}🦀", "a".repeat(253)), || true)
                .await
                .unwrap();
        } else {
            assert!(client.text("aaaλ", || true).await.is_err());
            assert!(client.text("a\u{ff09}", || true).await.is_err());
            assert!(client.text("a?", || true).await.is_err());
            assert!(client.keys(&[0xffe3, 0xffff]).is_err());
            assert!(client.motion(1000, 0).is_err());
            assert!(client.scroll(i32::MAX).is_err());
            client.motion(0, 999).unwrap();
            client.button(272, true).unwrap();
            client.button(272, false).unwrap();
            client.button(273, true).unwrap();
            client.button(274, true).unwrap();
            client.release_all_buttons().unwrap();
            client.scroll(-2).unwrap();
            client.keys(&[0xffe3, 97]).unwrap();
            client.text("aA", || true).await.unwrap();
            client.button(272, true).unwrap();
        }
        drop(client);
        let mut actions = Vec::new();
        let mut stops = 0;
        while stops < if unicode { 3 } else { 2 } {
            let action = match request(&server).await {
                R::Device(
                    _,
                    D::StartEmulating {
                        last_serial,
                        sequence,
                    },
                ) => {
                    actions.push(Action::Start(last_serial, sequence));
                    continue;
                }
                R::Device(_, D::StopEmulating { .. }) => {
                    actions.push(Action::Stop);
                    stops += 1;
                    continue;
                }
                R::PointerAbsolute(_, eis::pointer_absolute::Request::MotionAbsolute { x, y }) => {
                    Action::Motion(x, y)
                }
                R::Button(_, eis::button::Request::Button { button, state }) => {
                    Action::Button(button, state.into())
                }
                R::Scroll(_, eis::scroll::Request::ScrollDiscrete { x, y }) => Action::Wheel(x, y),
                R::Keyboard(_, eis::keyboard::Request::Key { key, state }) => {
                    Action::Key(key, state.into())
                }
                R::Text(_, eis::text::Request::Utf8 { text }) => Action::Text(text),
                other => panic!("unexpected {other:?}"),
            };
            actions.push(action);
            assert!(
                matches!(request(&server).await,R::Device(_,D::Frame{last_serial,..}) if last_serial==if unicode{12}else{11})
            );
        }
        actions
    }

    #[tokio::test]
    async fn sender_frames_and_preflight() {
        use Action::*;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), exercise(false))
                .await
                .unwrap(),
            [
                Start(10, 0),
                Start(11, 1),
                Motion(101., 1199.5),
                Button(272, 1),
                Button(272, 0),
                Button(273, 1),
                Button(274, 1),
                Button(273, 0),
                Button(274, 0),
                Wheel(0, -240),
                Key(29, 1),
                Key(38, 1),
                Key(38, 0),
                Key(29, 0),
                Key(38, 1),
                Key(38, 0),
                Key(42, 1),
                Key(38, 1),
                Key(38, 0),
                Key(42, 0),
                Button(272, 1),
                Button(272, 0),
                Stop,
                Stop
            ]
        );
    }
    #[tokio::test]
    async fn advertised_text_device_uses_utf8_frames() {
        use Action::*;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), exercise(true))
                .await
                .unwrap(),
            [
                Start(10, 0),
                Start(11, 1),
                Start(12, 2),
                Text("a".repeat(253)),
                Text("🦀".into()),
                Stop,
                Stop,
                Stop
            ]
        );
    }
}
