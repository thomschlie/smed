//! The running daemon: the state shared between the device thread, the LCD thread and one
//! thread per client.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use smed_client::{API_VERSION, ClientMessage, DeviceInfo, MAX_MESSAGE, ServerMessage, to_line};

use crate::config::{KeySettings, LcdSettings};
use crate::core::{Action, Core};
use crate::device::HidDevice;
use crate::frame;
use crate::init;
use crate::lcd::Lcd;
use crate::render::{self, Icon};
use crate::spnav;
use crate::usb::{self, LcdSink};

/// How long a write to a client may block before the client is dropped: a client that stops
/// reading must not stall the device.
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// The largest input report the device sends is 13 bytes; room to spare.
const REPORT_BUFFER: usize = 64;

/// Changes to the page within this time make one frame (a client sends several messages at
/// start).
const LCD_DEBOUNCE: Duration = Duration::from_millis(50);

/// After a failed frame, try again this often, this long apart (a device that was just
/// re-plugged can time out for a moment).
const LCD_RETRIES: u32 = 3;
const LCD_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Feature report: LCD brightness 0-100 (docs/protocol.md).
const REPORT_BRIGHTNESS: u8 = 0x11;

/// The first API version with the LCD messages.
const API_LCD: u32 = 2;

pub struct Shared {
    state: Mutex<State>,
    /// Wakes the LCD thread when `State::lcd_dirty` is set.
    lcd_wake: Condvar,
}

#[derive(Default)]
struct State {
    core: Core,
    device: Option<DeviceInfo>,
    handle: Option<Arc<dyn HidDevice>>,
    clients: Vec<Client>,
    next_client: u64,
    lcd: Lcd,
    /// The LCD's USB interface, while the device is there and it could be claimed.
    lcd_sink: Option<Arc<dyn LcdSink>>,
    /// The LCD needs a new frame (and brightness).
    lcd_dirty: bool,
    /// The clients of the spnav socket (docs/spnav.md), and what they get of the messages.
    spnav: Vec<SpnavClient>,
    spnav_events: spnav::Translator,
    /// The device's hidraw node, for spnav's `DEV_PATH`.
    device_path: Option<String>,
}

struct Client {
    id: u64,
    api: u32,
    stream: UnixStream,
}

struct SpnavClient {
    id: u64,
    stream: UnixStream,
    protocol: spnav::Client,
}

impl State {
    fn apply(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Output(report) => {
                    if let Some(handle) = &self.handle
                        && let Err(error) = handle.write_output(&report)
                    {
                        eprintln!("smed: writing output report {report:02x?}: {error}");
                    }
                }
                Action::Send(message) => {
                    self.broadcast(&message);
                    // A key with a command: the callback to the client that has the LCD.
                    if let ServerMessage::Key {
                        key,
                        press,
                        down: true,
                        ..
                    } = &message
                        && let Some((owner, command)) = self.lcd.command(key, *press)
                    {
                        self.send_to(owner, &command);
                    }
                }
            }
        }
    }

    /// Sends `message` to client `id` only; drops the client if it cannot take it.
    fn send_to(&mut self, id: u64, message: &ServerMessage) {
        let line = to_line(message);
        self.clients.retain_mut(|client| {
            client.id != id || client.stream.write_all(line.as_bytes()).is_ok()
        });
    }

    /// Sends `message` to every API client, and its spnav event, if it has one, to every spnav
    /// client; drops a client that cannot take it.
    fn broadcast(&mut self, message: &ServerMessage) {
        let line = to_line(message);
        self.clients
            .retain_mut(|client| client.stream.write_all(line.as_bytes()).is_ok());
        if let Some(event) = self.spnav_events.event(message, Instant::now()) {
            self.spnav.retain_mut(|client| {
                client
                    .protocol
                    .encode(&event)
                    .is_none_or(|packet| client.stream.write_all(&packet).is_ok())
            });
        }
    }

    /// Bytes from spnav client `id`: its answers go back. `false` when the client is gone.
    fn spnav_bytes(&mut self, id: u64, bytes: &[u8]) -> bool {
        let device = self.device.as_ref().map(|info| spnav::DeviceView {
            info,
            path: self.device_path.as_deref(),
        });
        let Some(client) = self.spnav.iter_mut().find(|client| client.id == id) else {
            return false;
        };
        let named = client.protocol.name().is_some();
        let answer = client.protocol.on_bytes(bytes, device);
        if !named && let Some(name) = client.protocol.name() {
            eprintln!("smed: spnav client {id} is {name}");
        }
        if answer.is_empty() || client.stream.write_all(&answer).is_ok() {
            return true;
        }
        self.spnav.retain(|client| client.id != id);
        false
    }

    fn state_message(&self, api: u32) -> ServerMessage {
        ServerMessage::State {
            device: self.device.clone(),
            lock: self.core.lock(),
            lcd: (api >= API_LCD).then_some(self.lcd_sink.is_some()),
        }
    }

    fn lcd_message(&self, client: u64) -> ServerMessage {
        let settings = self.lcd.settings();
        ServerMessage::Lcd {
            owner: self.lcd.owner() == Some(client),
            brightness: settings.brightness,
            text_size: settings.text_size,
            theme: settings.theme,
        }
    }

    /// Sends `lcd` to every client that speaks API 2: after a change of owner or settings.
    fn broadcast_lcd(&mut self) {
        let lines: Vec<(u64, String)> = self
            .clients
            .iter()
            .filter(|client| client.api >= API_LCD)
            .map(|client| (client.id, to_line(&self.lcd_message(client.id))))
            .collect();
        self.clients.retain_mut(|client| {
            lines
                .iter()
                .find(|(id, _)| *id == client.id)
                .is_none_or(|(_, line)| client.stream.write_all(line.as_bytes()).is_ok())
        });
    }
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Self::with_settings(LcdSettings::default(), KeySettings::default())
    }

    /// With the settings from the config file.
    pub fn with_settings(lcd: LcdSettings, keys: KeySettings) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                core: Core::new(keys.long_press()),
                lcd: Lcd::new(lcd),
                ..State::default()
            }),
            lcd_wake: Condvar::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves the state usable: every field stays valid.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Asks the LCD thread for a new frame.
    fn redraw(&self, state: &mut State) {
        state.lcd_dirty = true;
        self.lcd_wake.notify_all();
    }

    /// Runs `device` until it goes away: the init sequence, then every report through the core,
    /// which also gets the time when a key press is due to change (a long press, a short one's end).
    /// `path` is its node (for spnav clients), `lcd` its LCD interface, if it could be claimed.
    /// Returns the read error that ended it, or `Ok` at end of file.
    pub fn run_device(
        &self,
        device: Arc<dyn HidDevice>,
        info: DeviceInfo,
        path: Option<String>,
        lcd: Option<Arc<dyn LcdSink>>,
    ) -> io::Result<()> {
        {
            let mut state = self.state();
            let led = state.core.led_report();
            init::run(device.as_ref(), &led)?;
            state.handle = Some(device.clone());
            state.device = Some(info.clone());
            state.device_path = path;
            state.lcd_sink = lcd;
            self.redraw(&mut state);
            state.broadcast(&ServerMessage::Device { device: Some(info) });
        }
        let mut buf = [0_u8; REPORT_BUFFER];
        let result = loop {
            let deadline = self.state().core.next_deadline();
            let timeout = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            let read = device.read_report(&mut buf, timeout);
            let now = Instant::now();
            match read {
                Ok(Some(0)) => break Ok(()),
                Ok(len) => {
                    let mut state = self.state();
                    let actions = match len {
                        Some(len) => state.core.on_report(&buf[..len], now),
                        None => state.core.tick(now),
                    };
                    state.apply(actions);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => break Err(error),
            }
        };
        let mut state = self.state();
        state.handle = None;
        state.device = None;
        state.device_path = None;
        state.lcd_sink = None;
        let actions = state.core.device_gone();
        state.apply(actions);
        state.broadcast(&ServerMessage::Device { device: None });
        result
    }

    /// The LCD thread: waits for a change, lets more changes arrive for [`LCD_DEBOUNCE`], then
    /// draws; retries a failed frame up to [`LCD_RETRIES`] times. Never returns.
    pub fn run_lcd(&self) {
        let mut failures = 0;
        loop {
            {
                let mut state = self.state();
                while !state.lcd_dirty {
                    state = self
                        .lcd_wake
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
            std::thread::sleep(LCD_DEBOUNCE);
            if self.draw() {
                failures = 0;
            } else if failures < LCD_RETRIES {
                failures += 1;
                std::thread::sleep(LCD_RETRY_DELAY);
                let mut state = self.state();
                self.redraw(&mut state);
            } else {
                failures = 0;
            }
        }
    }

    /// Sends the brightness and the current page to the device, if there is one. Drawing
    /// happens outside the lock. False when a write to the device failed.
    pub fn draw(&self) -> bool {
        let (page, settings, handle, sink) = {
            let mut state = self.state();
            state.lcd_dirty = false;
            (
                state.lcd.page(),
                state.lcd.settings(),
                state.handle.clone(),
                state.lcd_sink.clone(),
            )
        };
        let mut ok = true;
        // 3DxWare sends the brightness with every page; without it the LCD stays dark.
        if let Some(handle) = handle
            && let Err(error) = handle.set_feature(&[REPORT_BRIGHTNESS, settings.brightness])
        {
            eprintln!("smed: setting LCD brightness: {error}");
            ok = false;
        }
        if let Some(sink) = sink {
            let canvas = render::render(&page, &settings);
            let frame = frame::encode(canvas.data());
            if let Err(error) = usb::send(sink.as_ref(), &frame) {
                eprintln!("smed: sending an LCD frame: {error}");
                ok = false;
            }
        }
        ok
    }

    /// Talks to one client until it disconnects.
    pub fn serve_client(&self, stream: UnixStream) -> io::Result<()> {
        stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))?;
        let mut writer = stream.try_clone()?;
        let mut lines = BufReader::new(stream).lines();

        let Some(first) = lines.next().transpose()? else {
            return Ok(());
        };
        let (api, name) = match serde_json::from_str::<ClientMessage>(&first) {
            Ok(ClientMessage::Hello { api, client }) if api >= 1 => (api.min(API_VERSION), client),
            Ok(ClientMessage::Hello { api, .. }) => {
                return send_error(&mut writer, &format!("unsupported API version {api}"));
            }
            _ => return send_error(&mut writer, "expected hello"),
        };
        let id = {
            let mut state = self.state();
            let hello = ServerMessage::Hello {
                api,
                server: format!("smed {}", env!("CARGO_PKG_VERSION")),
            };
            state.next_client += 1;
            let id = state.next_client;
            writer.write_all(to_line(&hello).as_bytes())?;
            writer.write_all(to_line(&state.state_message(api)).as_bytes())?;
            if api >= API_LCD {
                writer.write_all(to_line(&state.lcd_message(id)).as_bytes())?;
            }
            state.clients.push(Client {
                id,
                api,
                stream: writer.try_clone()?,
            });
            state.lcd.connect(id, &name);
            id
        };
        eprintln!("smed: client {id} ({name}) connected, API {api}");

        let result: io::Result<()> = (|| {
            for line in lines {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                // API 1 lines are as before; the limit came with the icons of API 2.
                if api >= API_LCD && line.len() > MAX_MESSAGE {
                    let message = ServerMessage::Error {
                        message: format!("message longer than {MAX_MESSAGE} bytes"),
                    };
                    writer.write_all(to_line(&message).as_bytes())?;
                    continue;
                }
                let mut state = self.state();
                match serde_json::from_str::<ClientMessage>(&line) {
                    Ok(ClientMessage::SetLock { on }) => {
                        let actions = state.core.set_lock(on);
                        state.apply(actions);
                    }
                    Ok(ClientMessage::GetState) => {
                        writer.write_all(to_line(&state.state_message(api)).as_bytes())?;
                    }
                    Ok(ClientMessage::GetScreen) if api >= API_LCD => {
                        // Drawing takes a few milliseconds: not under the lock.
                        let snapshot = (state.lcd.page(), state.lcd.settings());
                        drop(state);
                        let message = screen_message(&snapshot.0, &snapshot.1);
                        writer.write_all(to_line(&message).as_bytes())?;
                    }
                    Ok(message) if api >= API_LCD => {
                        if let Err(message) = self.lcd_request(&mut state, id, message) {
                            let error = ServerMessage::Error { message };
                            writer.write_all(to_line(&error).as_bytes())?;
                        }
                    }
                    // API 1 knows none of the other messages.
                    Ok(_) => {}
                    // To an API 1 client an API 2 type is unknown, so ignored, as in v1.
                    Err(_) if api < API_LCD && is_api_2_type(&line) => {}
                    Err(error) => {
                        let message = ServerMessage::Error {
                            message: format!("invalid message: {error}"),
                        };
                        writer.write_all(to_line(&message).as_bytes())?;
                    }
                }
            }
            Ok(())
        })();
        let mut state = self.state();
        state.clients.retain(|client| client.id != id);
        if state.lcd.disconnect(id) {
            self.redraw(&mut state);
            state.broadcast_lcd();
        }
        drop(state);
        eprintln!("smed: client {id} ({name}) disconnected");
        result
    }

    /// Serves one client of the spnav socket (docs/spnav.md) until it disconnects.
    pub fn serve_spnav(&self, stream: UnixStream) -> io::Result<()> {
        stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))?;
        let mut reader = stream.try_clone()?;
        let id = {
            let mut state = self.state();
            state.next_client += 1;
            let id = state.next_client;
            state.spnav.push(SpnavClient {
                id,
                stream,
                protocol: spnav::Client::new(),
            });
            id
        };
        eprintln!("smed: spnav client {id} connected");
        let mut buf = [0_u8; 4 * spnav::PACKET];
        let result = loop {
            match reader.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(len) => {
                    if !self.state().spnav_bytes(id, &buf[..len]) {
                        break Ok(());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => break Err(error),
            }
        };
        let mut state = self.state();
        let name = state
            .spnav
            .iter()
            .find(|client| client.id == id)
            .and_then(|client| client.protocol.name().map(str::to_owned));
        state.spnav.retain(|client| client.id != id);
        drop(state);
        match name {
            Some(name) => eprintln!("smed: spnav client {id} ({name}) disconnected"),
            None => eprintln!("smed: spnav client {id} disconnected"),
        }
        result
    }

    /// One API 2 request of client `id`; `Err` is the message for an `error` reply.
    fn lcd_request(
        &self,
        state: &mut State,
        id: u64,
        message: ClientMessage,
    ) -> Result<(), String> {
        // A problem that does not stop the request (an unknown id): reported after it.
        let mut error = None;
        let shown = match message {
            ClientMessage::SetIcon {
                id: icon_id,
                svg,
                png,
            } => {
                let icon = match (svg, png) {
                    (Some(svg), None) => Icon::from_svg(&svg),
                    (None, Some(png)) => Icon::from_png_base64(&png),
                    _ => Err("set_icon needs exactly one of svg and png".into()),
                }
                .map_err(|e| format!("icon {icon_id}: {e}"))?;
                state.lcd.set_icon(id, icon_id, icon)
            }
            ClientMessage::SetCommands { app, commands } => {
                let outcome = state.lcd.set_commands(id, app, commands);
                error = outcome.error;
                outcome.redraw
            }
            ClientMessage::SetEnvironments { environments } => {
                let outcome = state.lcd.set_environments(id, environments);
                error = outcome.error;
                outcome.redraw
            }
            ClientMessage::SetEnvironment { id: environment } => {
                let outcome = state.lcd.set_environment(id, environment);
                error = outcome.error;
                outcome.redraw
            }
            ClientMessage::SetUnavailable { commands } => state.lcd.set_unavailable(id, commands),
            ClientMessage::Focus { on } => {
                let changed = state.lcd.focus(id, on);
                if changed {
                    state.broadcast_lcd();
                }
                changed
            }
            ClientMessage::SetLcd {
                brightness,
                text_size,
                theme,
            } => {
                let changed = state.lcd.set(brightness, text_size, theme);
                if changed {
                    state.broadcast_lcd();
                } else {
                    // The answer to set_lcd, also when nothing changed.
                    let line = to_line(&state.lcd_message(id));
                    if let Some(client) = state.clients.iter_mut().find(|c| c.id == id) {
                        let _ = client.stream.write_all(line.as_bytes());
                    }
                }
                changed
            }
            ClientMessage::Hello { .. }
            | ClientMessage::SetLock { .. }
            | ClientMessage::GetState
            | ClientMessage::GetScreen
            | ClientMessage::Unknown => false,
            // A type a newer smed-client added and this smed does not handle yet.
            _ => false,
        };
        if shown {
            self.redraw(state);
        }
        error.map_or(Ok(()), Err)
    }
}

/// Whether `line` is one of the message types API 2 added.
fn is_api_2_type(line: &str) -> bool {
    const TYPES: [&str; 8] = [
        "set_icon",
        "set_commands",
        "set_environments",
        "set_environment",
        "set_unavailable",
        "focus",
        "set_lcd",
        "get_screen",
    ];
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| value.get("type")?.as_str().map(|t| TYPES.contains(&t)))
        .unwrap_or(false)
}

/// `screen`: `page` drawn as it goes to the device, as a base64 PNG.
fn screen_message(page: &render::Page, settings: &LcdSettings) -> ServerMessage {
    match render::render(page, settings).encode_png() {
        Ok(png) => ServerMessage::Screen {
            png: base64::engine::general_purpose::STANDARD.encode(png),
        },
        Err(error) => ServerMessage::Error {
            message: format!("encoding the screen: {error}"),
        },
    }
}

fn send_error(writer: &mut UnixStream, message: &str) -> io::Result<()> {
    let error = ServerMessage::Error {
        message: message.to_owned(),
    };
    writer.write_all(to_line(&error).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Fake, Written};
    use crate::render::Page;
    use crate::usb::FakeLcd;
    use smed_client::{Press, TextSize, Theme};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn read(reader: &mut BufReader<UnixStream>) -> ServerMessage {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn connect(shared: &Arc<Shared>) -> (UnixStream, BufReader<UnixStream>) {
        let (client, server) = UnixStream::pair().unwrap();
        let shared = shared.clone();
        std::thread::spawn(move || shared.serve_client(server));
        let reader = BufReader::new(client.try_clone().unwrap());
        (client, reader)
    }

    fn info() -> DeviceInfo {
        DeviceInfo::new(0x256f, 0xc633, "SpaceMouse Enterprise", Some("4.42".into()))
    }

    fn lcd(owner: bool, brightness: u8) -> ServerMessage {
        ServerMessage::Lcd {
            owner,
            brightness,
            text_size: TextSize::Small,
            theme: Theme::Light,
        }
    }

    /// Connects with `api`, reads the handshake; returns the client after it.
    fn hello(shared: &Arc<Shared>, api: u32, name: &str) -> (UnixStream, BufReader<UnixStream>) {
        let (mut client, mut reader) = connect(shared);
        writeln!(
            client,
            r#"{{"type":"hello","api":{api},"client":"{name}"}}"#
        )
        .unwrap();
        assert!(matches!(read(&mut reader), ServerMessage::Hello { .. }));
        assert!(matches!(read(&mut reader), ServerMessage::State { .. }));
        if api >= 2 {
            assert!(matches!(read(&mut reader), ServerMessage::Lcd { .. }));
        }
        (client, reader)
    }

    /// Sends `lines`, then `get_state`, and reads up to its answer: then smed has handled
    /// them all. Returns what came before the `state`.
    fn exchange(
        client: &mut UnixStream,
        reader: &mut BufReader<UnixStream>,
        lines: &[&str],
    ) -> Vec<ServerMessage> {
        for line in lines {
            writeln!(client, "{line}").unwrap();
        }
        writeln!(client, r#"{{"type":"get_state"}}"#).unwrap();
        let mut seen = Vec::new();
        loop {
            match read(reader) {
                ServerMessage::State { .. } => return seen,
                other => seen.push(other),
            }
        }
    }

    /// A device and an LCD interface that stay attached, without a device thread.
    fn attach(shared: &Arc<Shared>) -> (Arc<Fake>, Arc<FakeLcd>) {
        let hid = Arc::new(Fake::default());
        let sink = Arc::new(FakeLcd::default());
        let mut state = shared.state();
        state.handle = Some(hid.clone());
        state.lcd_sink = Some(sink.clone());
        (hid, sink)
    }

    const ICON: &str = r#"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 4 4'><rect width='4' height='4' fill='currentColor'/></svg>"#;

    fn key(name: &str, id: u8, down: bool) -> ServerMessage {
        ServerMessage::Key {
            key: name.into(),
            id,
            press: Press::Short,
            down,
        }
    }

    #[test]
    fn a_client_sees_handshake_device_keys_lock_and_removal() {
        let shared = Shared::new();
        let (mut client, mut reader) = connect(&shared);
        client
            .write_all(b"{\"type\":\"hello\",\"api\":7,\"client\":\"test\"}\n")
            .unwrap();
        assert_eq!(
            read(&mut reader),
            ServerMessage::Hello {
                api: 2,
                server: format!("smed {}", env!("CARGO_PKG_VERSION"))
            }
        );
        assert_eq!(
            read(&mut reader),
            ServerMessage::State {
                device: None,
                lock: false,
                lcd: Some(false)
            }
        );
        assert_eq!(read(&mut reader), lcd(false, 100));

        let mut lock = vec![0_u8; 13];
        lock[0] = 0x1c;
        lock[1] = 27;
        let device = Arc::new(Fake::with_reports([
            lock,
            vec![0x01, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0],
        ]));
        shared
            .run_device(device.clone(), info(), None, None)
            .unwrap();

        assert_eq!(
            read(&mut reader),
            ServerMessage::Device {
                device: Some(info())
            }
        );
        assert_eq!(read(&mut reader), key("lock", 27, true));
        assert_eq!(read(&mut reader), ServerMessage::Lock { on: true });
        assert_eq!(
            read(&mut reader),
            ServerMessage::Motion {
                t: [1, 2, 3],
                r: [0, 0, 0]
            }
        );
        assert_eq!(read(&mut reader), key("lock", 27, false));
        assert_eq!(read(&mut reader), ServerMessage::Device { device: None });

        let written = device.written();
        assert_eq!(
            written[2],
            Written::Output(vec![0x04, 0x01]),
            "init LED: unlocked"
        );
        assert_eq!(written.last(), Some(&Written::Output(vec![0x04, 0x03])));

        client
            .write_all(b"{\"type\":\"set_lock\",\"on\":false}\n{\"type\":\"get_state\"}\n")
            .unwrap();
        assert_eq!(read(&mut reader), ServerMessage::Lock { on: false });
        assert_eq!(
            read(&mut reader),
            ServerMessage::State {
                device: None,
                lock: false,
                lcd: Some(false)
            }
        );
    }

    #[test]
    fn no_hello_no_service() {
        let shared = Shared::new();
        let (mut client, mut reader) = connect(&shared);
        client.write_all(b"{\"type\":\"get_state\"}\n").unwrap();
        assert_eq!(
            read(&mut reader),
            ServerMessage::Error {
                message: "expected hello".into()
            }
        );
        let mut rest = String::new();
        assert_eq!(
            reader.read_line(&mut rest).unwrap(),
            0,
            "smed closed the connection"
        );
    }

    #[test]
    fn a_bad_line_gets_an_error_and_the_connection_stays() {
        let shared = Shared::new();
        let (mut client, mut reader) = connect(&shared);
        client
            .write_all(b"{\"type\":\"hello\",\"api\":1,\"client\":\"t\"}\nnot json\n{\"type\":\"get_state\"}\n")
            .unwrap();
        read(&mut reader);
        read(&mut reader);
        assert!(matches!(read(&mut reader), ServerMessage::Error { .. }));
        assert!(matches!(read(&mut reader), ServerMessage::State { .. }));
    }

    #[test]
    fn api_version_0_gets_an_error_and_the_connection_closes() {
        let shared = Shared::new();
        let (mut client, mut reader) = connect(&shared);
        client
            .write_all(b"{\"type\":\"hello\",\"api\":0,\"client\":\"t\"}\n")
            .unwrap();
        assert_eq!(
            read(&mut reader),
            ServerMessage::Error {
                message: "unsupported API version 0".into()
            }
        );
        let mut rest = String::new();
        reader.read_line(&mut rest).unwrap();
        assert_eq!(rest, "", "nothing after the error");
        assert!(shared.state().clients.is_empty());
    }

    #[test]
    fn an_api_1_client_sees_nothing_of_the_lcd() {
        let shared = Shared::new();
        let (mut client, mut reader) = connect(&shared);
        client
            .write_all(b"{\"type\":\"hello\",\"api\":1,\"client\":\"old\"}\n")
            .unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains(r#""api":1"#));
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            line, "{\"type\":\"state\",\"device\":null,\"lock\":false}\n",
            "the v1 state line, without lcd"
        );
        let seen = exchange(
            &mut client,
            &mut reader,
            &[
                r#"{"type":"set_lcd","brightness":10}"#,
                r#"{"type":"focus","on":true}"#,
                r#"{"type":"set_lcd","theme":"blue"}"#,
                r#"{"type":"set_environment"}"#,
                r#"{"type":"set_unavailable","commands":["line"]}"#,
                // Malformed: only the type tells an API 1 client to ignore it.
                r#"{"type":"set_unavailable","commands":"line"}"#,
                r#"{"type":"get_screen"}"#,
                &format!(
                    r#"{{"type":"set_icon","id":"big","png":"{}"}}"#,
                    "A".repeat(MAX_MESSAGE)
                ),
            ],
        );
        assert!(seen.is_empty(), "ignored: {seen:?}");
        assert_eq!(shared.state().lcd.settings().brightness, 100);
        assert_eq!(shared.state().lcd.owner(), None);
    }

    #[test]
    fn the_focused_client_page_reaches_the_lcd() {
        let shared = Shared::new();
        let (hid, sink) = attach(&shared);
        let (mut client, mut reader) = hello(&shared, 2, "demo");
        let seen = exchange(
            &mut client,
            &mut reader,
            &[
                &format!(r#"{{"type":"set_icon","id":"pen","svg":"{ICON}"}}"#),
                r#"{"type":"set_commands","app":{"name":"Demo","icon":"pen"},"commands":[{"id":"line","label":"Line","icon":"pen"}]}"#,
                r#"{"type":"set_environments","environments":[{"id":"sketch","name":"Sketch","keys":{"1":"line"}}]}"#,
            ],
        );
        assert!(seen.is_empty(), "{seen:?}");
        assert!(!shared.state().lcd_dirty, "not shown without focus");

        let seen = exchange(&mut client, &mut reader, &[r#"{"type":"focus","on":true}"#]);
        assert_eq!(seen, vec![lcd(true, 100)]);
        assert!(shared.state().lcd_dirty);
        let page = shared.state().lcd.page();
        assert_eq!(page.title, "Demo");
        assert_eq!(page.tiles[0].as_ref().unwrap().label, "Line");

        assert!(shared.draw());
        assert!(!shared.state().lcd_dirty);
        assert_eq!(hid.written(), vec![Written::Feature(vec![0x11, 100])]);
        let transfers = sink.transfers();
        assert_eq!(transfers.len(), 2, "header and image");
        assert_eq!(transfers[0][0], 0x11);
        assert_eq!(
            u32::from_le_bytes(transfers[0][2..6].try_into().unwrap()) as usize,
            transfers[1].len()
        );
    }

    #[test]
    fn set_lcd_changes_settings_for_everyone_and_always_answers() {
        let shared = Shared::new();
        let (hid, _sink) = attach(&shared);
        let (mut a, mut a_reader) = hello(&shared, 2, "a");
        let (mut b, mut b_reader) = hello(&shared, 2, "b");
        let seen = exchange(
            &mut a,
            &mut a_reader,
            &[r#"{"type":"set_lcd","brightness":30,"theme":"dark"}"#],
        );
        let changed = ServerMessage::Lcd {
            owner: false,
            brightness: 30,
            text_size: TextSize::Small,
            theme: Theme::Dark,
        };
        assert_eq!(seen, vec![changed.clone()]);
        assert_eq!(exchange(&mut b, &mut b_reader, &[]), vec![changed.clone()]);
        assert!(shared.state().lcd_dirty, "settings redraw");
        shared.draw();
        assert_eq!(hid.written(), vec![Written::Feature(vec![0x11, 30])]);

        let seen = exchange(
            &mut a,
            &mut a_reader,
            &[r#"{"type":"set_lcd","brightness":30}"#],
        );
        assert_eq!(seen, vec![changed], "answered without a change");
        assert!(
            exchange(&mut b, &mut b_reader, &[]).is_empty(),
            "others hear nothing"
        );
        assert!(!shared.state().lcd_dirty);
    }

    #[test]
    fn focus_moves_between_clients_and_goes_with_a_disconnect() {
        let shared = Shared::new();
        let (mut a, mut a_reader) = hello(&shared, 2, "a");
        let (mut b, mut b_reader) = hello(&shared, 2, "b");
        assert_eq!(
            exchange(&mut a, &mut a_reader, &[r#"{"type":"focus","on":true}"#]),
            vec![lcd(true, 100)]
        );
        assert_eq!(exchange(&mut b, &mut b_reader, &[]), vec![lcd(false, 100)]);
        assert_eq!(
            exchange(&mut b, &mut b_reader, &[r#"{"type":"focus","on":true}"#]),
            vec![lcd(true, 100)]
        );
        assert_eq!(exchange(&mut a, &mut a_reader, &[]), vec![lcd(false, 100)]);
        shared.state().lcd_dirty = false;
        drop(b);
        drop(b_reader);
        // a hears that nobody has the LCD now.
        assert_eq!(read(&mut a_reader), lcd(false, 100));
        assert_eq!(shared.state().lcd.owner(), None);
        assert!(shared.state().lcd_dirty, "back to smed's page");
    }

    #[test]
    fn bad_icons_and_long_lines_get_an_error_and_the_connection_stays() {
        let shared = Shared::new();
        let (mut client, mut reader) = hello(&shared, 2, "t");
        let long = format!(
            r#"{{"type":"set_icon","id":"big","png":"{}"}}"#,
            "A".repeat(MAX_MESSAGE)
        );
        let seen = exchange(
            &mut client,
            &mut reader,
            &[
                r#"{"type":"set_icon","id":"x","svg":"<svg"}"#,
                r#"{"type":"set_icon","id":"x"}"#,
                &format!(r#"{{"type":"set_icon","id":"x","svg":"{ICON}","png":"AAAA"}}"#),
                &long,
                r#"{"type":"set_lcd","theme":"blue"}"#,
            ],
        );
        assert_eq!(seen.len(), 5, "{seen:?}");
        for message in &seen {
            assert!(
                matches!(message, ServerMessage::Error { .. }),
                "{message:?}"
            );
        }
        if let ServerMessage::Error { message } = &seen[0] {
            assert!(message.starts_with("icon x: invalid SVG"), "{message}");
        }
    }

    /// An LCD interface whose every transfer fails; counts them. A failed frame stops at its
    /// header, so the count is the number of frames tried.
    #[derive(Default)]
    struct BrokenLcd(AtomicUsize);

    impl BrokenLcd {
        fn tries(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl LcdSink for BrokenLcd {
        fn bulk_out(&self, _: &[u8]) -> io::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::from(io::ErrorKind::TimedOut))
        }
    }

    #[test]
    fn a_failed_frame_is_reported_for_a_retry() {
        let shared = Shared::new();
        shared.state().lcd_sink = Some(Arc::new(BrokenLcd::default()));
        assert!(!shared.draw());
        shared.state().lcd_sink = Some(Arc::new(FakeLcd::default()));
        assert!(shared.draw());
    }

    #[test]
    fn the_lcd_thread_draws_a_change_and_retries_a_failed_frame_three_times() {
        let shared = Shared::new();
        let sink = Arc::new(BrokenLcd::default());
        shared.state().lcd_sink = Some(sink.clone());
        let lcd = shared.clone();
        // Never returns; it waits for the next change once it has given up.
        std::thread::spawn(move || lcd.run_lcd());
        {
            let mut state = shared.state();
            shared.redraw(&mut state);
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        while sink.tries() < 1 + LCD_RETRIES as usize && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            sink.tries(),
            1 + LCD_RETRIES as usize,
            "the frame and 3 retries"
        );
        std::thread::sleep(LCD_RETRY_DELAY + Duration::from_millis(500));
        assert_eq!(sink.tries(), 1 + LCD_RETRIES as usize, "then it gives up");
    }

    #[test]
    fn with_settings_starts_with_those_settings() {
        let settings = LcdSettings {
            brightness: 40,
            text_size: TextSize::Large,
            theme: Theme::Dark,
        };
        let keys = KeySettings { long_press_ms: 300 };
        let shared = Shared::with_settings(settings, keys);
        let mut state = shared.state();
        assert_eq!(state.lcd.settings(), settings);
        let now = Instant::now();
        state.core.on_report(&keys_report(0x1c, &[13]), now);
        assert_eq!(
            state.core.next_deadline(),
            Some(now + Duration::from_millis(300))
        );
    }

    /// A device that reads as scripted: a report or an error, end of file once the script is
    /// done.
    struct ScriptedDevice(Mutex<VecDeque<io::Result<Vec<u8>>>>);

    impl ScriptedDevice {
        fn new(script: impl IntoIterator<Item = io::Result<Vec<u8>>>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(script.into_iter().collect())))
        }

        fn left(&self) -> usize {
            self.0.lock().unwrap().len()
        }
    }

    impl HidDevice for ScriptedDevice {
        fn read_report(&self, buf: &mut [u8], _: Option<Duration>) -> io::Result<Option<usize>> {
            match self.0.lock().unwrap().pop_front() {
                Some(Ok(report)) => {
                    buf[..report.len()].copy_from_slice(&report);
                    Ok(Some(report.len()))
                }
                Some(Err(error)) => Err(error),
                None => Ok(Some(0)),
            }
        }

        fn write_output(&self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }

        fn set_feature(&self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
    }

    /// Shift held, key 1 held long, both released at the same moment, as recorded from the device
    /// (#33): which reports come depends on the long-press mask it was given. The motion at the
    /// end marks the time after the release, before the device goes.
    struct ShiftAndLongKey {
        start: Instant,
        masked: Mutex<bool>,
        next: AtomicUsize,
    }

    impl ShiftAndLongKey {
        fn script(&self) -> Vec<(u64, Vec<u8>)> {
            let motion = vec![0x01, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0];
            if *self.masked.lock().unwrap() {
                vec![
                    (0, keys_report(0x1c, &[25])),
                    (700, keys_report(0x1d, &[13])),
                    (705, keys_report(0x1c, &[25])),
                    (800, keys_report(0x1d, &[])),
                    (900, motion),
                ]
            } else {
                vec![
                    (0, keys_report(0x1c, &[25])),
                    (30, keys_report(0x1c, &[13, 0, 25])),
                    (800, keys_report(0x1c, &[])),
                    (900, motion),
                ]
            }
        }
    }

    impl HidDevice for ShiftAndLongKey {
        fn read_report(
            &self,
            buf: &mut [u8],
            timeout: Option<Duration>,
        ) -> io::Result<Option<usize>> {
            let script = self.script();
            let Some((at, report)) = script.get(self.next.load(Ordering::SeqCst)) else {
                return Ok(Some(0));
            };
            let due = self.start + Duration::from_millis(*at);
            let wait = due.saturating_duration_since(Instant::now());
            if let Some(timeout) = timeout.filter(|&timeout| timeout < wait) {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            std::thread::sleep(wait);
            self.next.fetch_add(1, Ordering::SeqCst);
            buf[..report.len()].copy_from_slice(report);
            Ok(Some(report.len()))
        }

        fn write_output(&self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }

        fn set_feature(&self, report: &[u8]) -> io::Result<()> {
            if report[0] == 0x14 {
                *self.masked.lock().unwrap() = report[1..].iter().any(|&byte| byte != 0);
            }
            Ok(())
        }
    }

    #[test]
    fn shift_goes_up_with_a_long_pressed_key_released_at_the_same_moment() {
        let shared = Shared::new();
        let (_client, mut reader) = hello(&shared, 1, "app");
        let device = Arc::new(ShiftAndLongKey {
            start: Instant::now(),
            masked: Mutex::new(false),
            next: AtomicUsize::new(0),
        });
        shared.run_device(device, info(), None, None).unwrap();
        let mut seen = Vec::new();
        loop {
            match read(&mut reader) {
                ServerMessage::Key {
                    key, press, down, ..
                } => seen.push((key, press, down)),
                ServerMessage::Motion { .. } => break,
                _ => {}
            }
        }
        let event = |key: &str, press, down| (key.to_owned(), press, down);
        assert_eq!(
            seen,
            vec![
                event("shift", Press::Short, true),
                event("1", Press::Long, true),
                event("shift", Press::Short, false),
                event("1", Press::Long, false),
            ],
            "everything is up before the device moves on"
        );
    }

    #[test]
    fn an_interrupted_read_is_read_again() {
        let shared = Shared::new();
        let device = ScriptedDevice::new([
            Err(io::Error::from(io::ErrorKind::Interrupted)),
            Ok(keys_report(0x1c, &[27])),
        ]);
        shared
            .run_device(device.clone(), info(), None, None)
            .unwrap();
        assert_eq!(
            device.left(),
            0,
            "the report after the interruption was read"
        );
    }

    #[test]
    fn a_read_error_ends_the_device() {
        let shared = Shared::new();
        let device = ScriptedDevice::new([
            Err(io::Error::other("unplugged")),
            Ok(keys_report(0x1c, &[27])),
        ]);
        let error = shared
            .run_device(device.clone(), info(), None, None)
            .unwrap_err();
        assert_eq!(error.to_string(), "unplugged");
        assert_eq!(device.left(), 1, "nothing read after the error");
        assert_eq!(shared.state().device, None);
    }

    #[test]
    fn get_screen_returns_the_page_as_png_without_a_device() {
        let shared = Shared::new();
        let (mut client, mut reader) = hello(&shared, 2, "shot");
        let seen = exchange(&mut client, &mut reader, &[r#"{"type":"get_screen"}"#]);
        let [ServerMessage::Screen { png }] = seen.as_slice() else {
            panic!("{seen:?}");
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png)
            .unwrap();
        let image = resvg::tiny_skia::Pixmap::decode_png(&bytes).unwrap();
        let expected = render::render(&Page::placeholder(), &LcdSettings::default());
        assert_eq!(
            image.data(),
            expected.data(),
            "the same pixels as the frame"
        );
    }

    /// The orange disc of `smectl demo-page`, 32×32.
    const DISC_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAYAAABzenr0AAAAvklEQVR42t2XzQ2AIAxGWYAVnIYd2IEduoEHp2EHtnEDrQlcCII/0FYP70I03xMEWrXOk+JEfVFAIwZxCERcHNMjBSzika2Bj892Ezi+LFwIzgnx3VcC8CA4B54KLB3CE8tdAegYXp2JszXfBmGuCISBAqElYAeGJ2xNwBMI+DMBTRCe0CUBQyhgSgKOUMCVBIBQAEQKsC8B+0/Ivg3ZDyIRRzH7ZSTiOmYvSESUZCKKUhFluYjGRExr9s/ueAdSsKMVaIRG/QAAAABJRU5ErkJggg==";

    #[test]
    fn a_png_icon_is_taken_and_drawn_on_its_tile() {
        let shared = Shared::new();
        let (mut client, mut reader) = hello(&shared, 2, "png");
        let seen = exchange(
            &mut client,
            &mut reader,
            &[
                &format!(r#"{{"type":"set_icon","id":"disc","png":"{DISC_PNG}"}}"#),
                r#"{"type":"set_commands","app":{"name":"P"},"commands":[{"id":"c","label":"Disc","icon":"disc"}]}"#,
                r#"{"type":"set_environments","environments":[{"id":"e","name":"E","keys":{"1":"c"}}]}"#,
                r#"{"type":"focus","on":true}"#,
            ],
        );
        assert_eq!(seen, vec![lcd(true, 100)], "no error for the PNG");
        let page = shared.state().lcd.page();
        assert!(matches!(
            page.tiles[0].as_ref().and_then(|t| t.icon.as_deref()),
            Some(Icon::Png(_))
        ));
        // The disc's orange is in the drawn tile.
        let canvas = render::render(&page, &LcdSettings::default());
        let (x, y, w, h) = render::tile_rect(0);
        let orange = (x as u32..(x + w) as u32)
            .flat_map(|px| (y as u32..(y + h) as u32).map(move |py| (px, py)))
            .filter_map(|(px, py)| canvas.pixel(px, py))
            .any(|p| p.red() > 0xe0 && (0x70..0xa0).contains(&p.green()) && p.blue() < 0x40);
        assert!(orange, "the PNG is drawn");
    }

    #[test]
    fn a_message_of_exactly_256_kib_is_taken() {
        let shared = Shared::new();
        let (mut client, mut reader) = hello(&shared, 2, "big");
        let frame =
            r#"{"type":"set_commands","app":{"name":"Big"},"commands":[{"id":"c","label":""}]}"#;
        let label = "x".repeat(MAX_MESSAGE - frame.len());
        let line = frame.replace(r#""label":"""#, &format!(r#""label":"{label}""#));
        assert_eq!(line.len(), MAX_MESSAGE);
        let seen = exchange(&mut client, &mut reader, &[&line]);
        assert_eq!(seen, vec![], "no error");
        let id = shared.state().clients[0].id;
        shared.state().lcd.focus(id, true);
        assert_eq!(
            shared.state().lcd.page().title,
            "Big",
            "the catalogue was taken"
        );
    }

    #[test]
    fn an_otherwise_valid_message_over_256_kib_is_refused() {
        let shared = Shared::new();
        let (mut client, mut reader) = hello(&shared, 2, "big");
        let label = "x".repeat(MAX_MESSAGE);
        let big = format!(
            r#"{{"type":"set_commands","app":{{"name":"Big"}},"commands":[{{"id":"c","label":"{label}"}}]}}"#
        );
        let seen = exchange(&mut client, &mut reader, &[&big]);
        assert_eq!(
            seen,
            vec![ServerMessage::Error {
                message: format!("message longer than {MAX_MESSAGE} bytes")
            }]
        );
        assert_eq!(shared.state().lcd.page().title, "smed", "not applied");
        let id = shared.state().clients[0].id;
        shared.state().lcd.focus(id, true);
        assert_eq!(
            shared.state().lcd.page().title,
            "big",
            "the catalogue was not taken"
        );
    }

    fn keys_report(report: u8, ids: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0_u8; 13];
        bytes[0] = report;
        bytes[1..=ids.len()].copy_from_slice(ids);
        bytes
    }

    /// No report until the next long press or the end of a short one is due.
    fn silence() -> Vec<u8> {
        Vec::new()
    }

    #[test]
    fn a_key_with_a_command_calls_the_focused_client_back() {
        let shared = Shared::new();
        let (mut owner, mut owner_reader) = hello(&shared, 2, "app");
        let (mut other, mut other_reader) = hello(&shared, 2, "other");
        let (mut old, mut old_reader) = connect(&shared);
        writeln!(old, r#"{{"type":"hello","api":1,"client":"old"}}"#).unwrap();
        read(&mut old_reader);
        read(&mut old_reader);
        let seen = exchange(
            &mut owner,
            &mut owner_reader,
            &[
                r#"{"type":"set_commands","app":{"name":"App"},"commands":[{"id":"line","label":"Line"},{"id":"box","label":"Box"}]}"#,
                r#"{"type":"set_environments","environments":[{"id":"sketch","name":"Sketch","keys":{"1":"line"}},{"id":"part","name":"Part","keys":{"1":"box"}}]}"#,
                r#"{"type":"set_environment","id":"part"}"#,
                r#"{"type":"focus","on":true}"#,
            ],
        );
        assert_eq!(seen, vec![lcd(true, 100)]);
        exchange(&mut other, &mut other_reader, &[]);

        // Key 1 short, then key 2 (unassigned), then key 1 long.
        let device = Arc::new(Fake::with_reports([
            keys_report(0x1c, &[13]),
            keys_report(0x1c, &[]),
            silence(),
            keys_report(0x1c, &[14]),
            keys_report(0x1c, &[]),
            silence(),
            keys_report(0x1c, &[13]),
            silence(),
            keys_report(0x1c, &[]),
        ]));
        shared.run_device(device, info(), None, None).unwrap();

        let command = |press| ServerMessage::Command {
            id: "box".into(),
            env: "part".into(),
            key: "1".into(),
            press,
        };
        let key1 = |press, down| ServerMessage::Key {
            key: "1".into(),
            id: 13,
            press,
            down,
        };
        let seen = exchange(&mut owner, &mut owner_reader, &[]);
        let seen: Vec<_> = seen
            .into_iter()
            .filter(|m| !matches!(m, ServerMessage::Device { .. }))
            .collect();
        assert_eq!(
            seen,
            vec![
                key1(Press::Short, true),
                command(Press::Short),
                key1(Press::Short, false),
                key("2", 14, true),
                key("2", 14, false),
                key1(Press::Long, true),
                command(Press::Long),
                key1(Press::Long, false),
            ],
            "key first, then the command, on down only; none for an unassigned key"
        );
        for (client, reader) in [(&mut other, &mut other_reader), (&mut old, &mut old_reader)] {
            let seen = exchange(client, reader, &[]);
            assert!(
                !seen
                    .iter()
                    .any(|m| matches!(m, ServerMessage::Command { .. })),
                "only the owner gets the command: {seen:?}"
            );
            assert!(
                seen.contains(&key1(Press::Short, true)),
                "every client gets the key"
            );
        }
    }

    #[test]
    fn a_long_press_sends_the_long_command_and_unavailable_greys_the_tile() {
        let shared = Shared::new();
        let (mut owner, mut owner_reader) = hello(&shared, 2, "app");
        let seen = exchange(
            &mut owner,
            &mut owner_reader,
            &[
                r#"{"type":"set_commands","app":{"name":"App"},"commands":[{"id":"line","label":"Line"},{"id":"box","label":"Box"}]}"#,
                r#"{"type":"set_environments","environments":[{"id":"sketch","name":"Sketch","keys":{"1":"line"},"long_keys":{"1":"box"}}]}"#,
                r#"{"type":"focus","on":true}"#,
            ],
        );
        assert_eq!(seen, vec![lcd(true, 100)]);
        shared.state().lcd_dirty = false;
        let seen = exchange(
            &mut owner,
            &mut owner_reader,
            &[r#"{"type":"set_unavailable","commands":["box","later"]}"#],
        );
        assert!(seen.is_empty(), "no error for an unknown id: {seen:?}");
        assert!(shared.state().lcd_dirty, "redrawn");
        let page = shared.state().lcd.page();
        assert!(!page.tiles[0].as_ref().unwrap().unavailable);
        assert!(page.long[0].as_ref().unwrap().unavailable);

        // Key 1 short, then long.
        let device = Arc::new(Fake::with_reports([
            keys_report(0x1c, &[13]),
            keys_report(0x1c, &[]),
            silence(),
            keys_report(0x1c, &[13]),
            silence(),
            keys_report(0x1c, &[]),
        ]));
        shared.run_device(device, info(), None, None).unwrap();
        let commands: Vec<_> = exchange(&mut owner, &mut owner_reader, &[])
            .into_iter()
            .filter_map(|m| match m {
                ServerMessage::Command { id, press, .. } => Some((id, press)),
                _ => None,
            })
            .collect();
        assert_eq!(
            commands,
            vec![("line".into(), Press::Short), ("box".into(), Press::Long)],
            "the long command, although greyed"
        );
    }

    #[test]
    fn unknown_ids_get_an_error_and_the_rest_is_applied() {
        let shared = Shared::new();
        let (mut client, mut reader) = hello(&shared, 2, "app");
        let seen = exchange(
            &mut client,
            &mut reader,
            &[
                r#"{"type":"set_commands","app":{"name":"App","icon":"nope"},"commands":[{"id":"line","label":"Line"}]}"#,
                r#"{"type":"set_environments","environments":[{"id":"e","name":"E","keys":{"1":"line","2":"gone","13":"line"}}]}"#,
                r#"{"type":"set_environment","id":"missing"}"#,
                r#"{"type":"focus","on":true}"#,
            ],
        );
        let error = |message: &str| ServerMessage::Error {
            message: message.into(),
        };
        assert_eq!(
            seen,
            vec![
                error("unknown icon: nope"),
                // Keys in name order, as JSON objects have none.
                error("e: no key \"13\"; e: unknown command gone"),
                error("unknown environment missing"),
                lcd(true, 100),
            ],
            "the connection stays"
        );
        let page = shared.state().lcd.page();
        assert_eq!(page.title, "App");
        assert_eq!(
            page.tiles[0].as_ref().unwrap().label,
            "Line",
            "the rest applied"
        );
        assert!(
            page.tiles[1].is_none(),
            "the unknown command's key is empty"
        );
    }

    /// A spnav client on a socket pair, served by a thread.
    fn spnav_connect(shared: &Arc<Shared>) -> UnixStream {
        let (client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let shared = shared.clone();
        std::thread::spawn(move || shared.serve_spnav(server));
        client
    }

    /// Waits until `count` spnav clients are registered (a v0 client gets no answer to wait for).
    fn spnav_clients(shared: &Arc<Shared>, count: usize) {
        let start = Instant::now();
        while shared.state().spnav.len() != count {
            assert!(start.elapsed() < Duration::from_secs(5), "spnav clients");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn spnav_packet(words: [i32; 8]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_ne_bytes()).collect()
    }

    fn spnav_read(client: &mut UnixStream) -> [i32; 8] {
        let mut bytes = [0_u8; 32];
        client.read_exact(&mut bytes).unwrap();
        let mut words = [0_i32; 8];
        for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<4>().0) {
            *word = i32::from_ne_bytes(*chunk);
        }
        words
    }

    const TAG: i32 = 0x7faa_0000;

    /// The protocol change to v1, as libspnav's `spnav_open` sends it.
    fn spnav_v1(client: &mut UnixStream) {
        client.write_all(&(TAG | 0x5501).to_ne_bytes()).unwrap();
        let mut answer = [0_u8; 4];
        client.read_exact(&mut answer).unwrap();
        assert_eq!(i32::from_ne_bytes(answer), TAG | 0x5501);
    }

    #[test]
    fn spnav_clients_get_keys_by_3dx_id_long_presses_motion_and_the_device() {
        let shared = Shared::new();
        let (_api, mut api_reader) = hello(&shared, 1, "api");
        let mut v1 = spnav_connect(&shared);
        spnav_v1(&mut v1);
        // spnav_client_name("blender"): no answer.
        let name = [
            0x1000,
            i32::from_ne_bytes(*b"blen"),
            i32::from_ne_bytes(*b"der\0"),
            0,
            0,
            0,
            0,
            7,
        ];
        v1.write_all(&spnav_packet(name)).unwrap();
        // Without a device, DEV_NAME fails; the answer also shows the name was taken in.
        v1.write_all(&spnav_packet([TAG | 0x2000, 0, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        assert_eq!(spnav_read(&mut v1), [TAG | 0x2000, 0, 0, 0, 0, 0, 0, -1]);
        let mut v0 = spnav_connect(&shared);
        // A v0 client sends its sensitivity as a float, no answer.
        v0.write_all(&2.0_f32.to_ne_bytes()).unwrap();
        spnav_clients(&shared, 2);
        let start = Instant::now();
        while shared.state().spnav[1].protocol.sensitivity() != 2.0 {
            assert!(start.elapsed() < Duration::from_secs(5), "v0 sensitivity");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(shared.state().spnav[0].protocol.name(), Some("blender"));

        let motion = |t: [i16; 3], r: [i16; 3]| {
            let mut report = vec![0x01];
            for axis in t.iter().chain(&r) {
                report.extend_from_slice(&axis.to_le_bytes());
            }
            report
        };
        let device = Arc::new(Fake::with_reports([
            keys_report(0x1c, &[3]),
            keys_report(0x1c, &[]),
            silence(),
            keys_report(0x1c, &[3]),
            silence(),
            keys_report(0x1c, &[]),
            keys_report(0x1c, &[26]),
            keys_report(0x1c, &[]),
            motion([1, 100, -5], [0, 0, 350]),
            motion([1, 0, 0], [0, 1, 0]),
            motion([0, 0, 0], [0, 0, 0]),
            keys_report(0x1c, &[27]),
            motion([0, 0, 9], [7, 7, 7]),
            keys_report(0x1c, &[]),
        ]));
        shared
            .run_device(device, info(), Some("/dev/hidraw7".into()), None)
            .unwrap();

        // The v1 client: the device, T short, T long as Bottom (7), Ctrl.
        assert_eq!(spnav_read(&mut v1), [3, 0, 0, 0x20e, 0x256f, 0xc633, 0, 0]);
        assert_eq!(spnav_read(&mut v1), [1, 3, 1, 0, 0, 0, 0, 0]);
        assert_eq!(spnav_read(&mut v1), [2, 3, 0, 0, 0, 0, 0, 0]);
        assert_eq!(spnav_read(&mut v1), [1, 7, 1, 0, 0, 0, 0, 0]);
        assert_eq!(spnav_read(&mut v1), [2, 7, 0, 0, 0, 0, 0, 0]);
        assert_eq!(spnav_read(&mut v1), [1, 26, 1, 0, 0, 0, 0, 0]);
        assert_eq!(spnav_read(&mut v1), [2, 26, 0, 0, 0, 0, 0, 0]);
        // Motion past the dead zone, then one all-zero event, then nothing.
        let first = spnav_read(&mut v1);
        // In spacenavd's frame: scaled to ±500, y/z and ry/rz swapped and inverted.
        assert_eq!(first[..7], [0, 0, 8, -142, 0, -500, 0]);
        assert_eq!(spnav_read(&mut v1)[..7], [0; 7]);
        // The Lock key: its button (27); with the lock on, rotation is zero.
        assert_eq!(spnav_read(&mut v1), [1, 27, 1, 0, 0, 0, 0, 0]);
        assert_eq!(
            spnav_read(&mut v1)[..7],
            [0, 0, -12, 0, 0, 0, 0],
            "rotation locked"
        );
        assert_eq!(spnav_read(&mut v1), [2, 27, 0, 0, 0, 0, 0, 0]);
        assert_eq!(spnav_read(&mut v1), [3, 1, 0, 0x20e, 0x256f, 0xc633, 0, 0]);

        // The v0 client: no device events, motion times its sensitivity 2.
        assert_eq!(spnav_read(&mut v0), [1, 3, 1, 0, 0, 0, 0, 0]);
        for _ in 0..5 {
            spnav_read(&mut v0);
        }
        assert_eq!(spnav_read(&mut v0)[..7], [0, 0, 16, -284, 0, -1000, 0]);

        // The API client still gets everything as before.
        assert_eq!(
            read(&mut api_reader),
            ServerMessage::Device {
                device: Some(info())
            }
        );
        assert_eq!(read(&mut api_reader), key("t", 3, true));
    }

    #[test]
    fn spnav_device_requests_name_the_device_and_its_node() {
        let shared = Shared::new();
        {
            let mut state = shared.state();
            state.device = Some(info());
            state.device_path = Some("/dev/hidraw7".into());
        }
        let mut client = spnav_connect(&shared);
        spnav_v1(&mut client);
        client
            .write_all(&spnav_packet([TAG | 0x2001, 0, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        let path = spnav_read(&mut client);
        assert_eq!((path[0], path[7]), (TAG | 0x2001, 12));
        let bytes = spnav_packet(path);
        assert_eq!(&bytes[4..16], b"/dev/hidraw7");
        client
            .write_all(&spnav_packet([TAG | 0x2003, 0, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        assert_eq!(
            spnav_read(&mut client),
            [TAG | 0x2003, 177, 0, 0, 0, 0, 0, 0]
        );
        // A configuration request fails and the connection stays.
        client
            .write_all(&spnav_packet([TAG | 0x3000, 0, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        assert_eq!(spnav_read(&mut client)[7], -1);
        client
            .write_all(&spnav_packet([TAG | 0x2002, 0, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        assert_eq!(spnav_read(&mut client), [TAG | 0x2002, 6, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn a_spnav_client_whose_answer_cannot_be_written_is_dropped_alone() {
        let shared = Shared::new();
        let mut stays = spnav_connect(&shared);
        spnav_v1(&mut stays);
        let mut deaf = spnav_connect(&shared);
        spnav_v1(&mut deaf);
        deaf.shutdown(std::net::Shutdown::Read).unwrap();
        deaf.write_all(&spnav_packet([TAG | 0x2002, 0, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        spnav_clients(&shared, 1);
        assert_eq!(shared.state().spnav[0].id, 1, "the other client stays");
    }

    #[test]
    fn a_spnav_client_that_goes_is_dropped() {
        let shared = Shared::new();
        let client = spnav_connect(&shared);
        spnav_clients(&shared, 1);
        drop(client);
        spnav_clients(&shared, 0);
        // A client that stops reading is dropped at a failed write, not waited for.
        let mut gone = spnav_connect(&shared);
        spnav_v1(&mut gone);
        gone.shutdown(std::net::Shutdown::Read).unwrap();
        spnav_clients(&shared, 1);
        let device = Arc::new(Fake::with_reports([keys_report(0x1c, &[3])]));
        shared.run_device(device, info(), None, None).unwrap();
        assert!(
            shared.state().spnav.is_empty(),
            "dropped at the failed write"
        );
        drop(gone);
    }
}
