//! The only boundary between the Tauri shell and the daemon.
use serde_json::Value;
use tauri::{AppHandle, Emitter, Manager, State};

pub type Reply<T> = Result<T, String>;

pub use backend::Bridge;

fn decode_layout(value: Value) -> Reply<seam_core::Layout> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}

#[cfg(all(feature = "mock-engine", not(feature = "real-engine")))]
mod backend {
    use super::*;
    use serde_json::json;
    use std::sync::{mpsc, Mutex};

    const DEMO: &str = include_str!("mock-space.json");
    fn demo() -> Value {
        serde_json::from_str(DEMO).expect("valid bundled demo space")
    }

    pub struct Bridge {
        state: Mutex<Value>,
        changes: mpsc::Sender<()>,
        receiver: Mutex<Option<mpsc::Receiver<()>>>,
        saved_demo: Mutex<Value>,
        demo_password: Mutex<Option<String>>,
        /// Password of the Space this mock currently owns, as the real vault would keep it.
        owner_password: Mutex<Option<String>>,
        /// The clipboard history: samples, never this computer's clipboard.
        clips: Mutex<Vec<Value>>,
    }

    #[test]
    fn page_cannot_change_file_drag() {
        let bridge = Bridge::start().unwrap();
        for stored in [false, true] {
            bridge.state.lock().unwrap()["options"]["fileDrag"] = json!(stored);
            bridge.state.lock().unwrap()["options"]["clipboardSync"] = json!(!stored);
            let mut options = bridge.snapshot().unwrap()["options"].take();
            options["fileDrag"] = json!(!stored);
            options["clipboardSync"] = json!(stored);
            bridge.options(options).unwrap();
            let saved = bridge.snapshot().unwrap();
            assert_eq!(saved["options"]["clipboardSync"], stored);
            assert_eq!(saved["options"]["fileDrag"], stored);
        }
    }

    fn mock_link(state: &mut Value, hint: Option<&str>, slow: Option<&str>, now_ms: u64) {
        let hint = hint.filter(|h| !h.is_empty());
        let slow = match slow {
            Some("1" | "out") => Some("out"),
            Some("in") => Some("in"),
            Some("both") => Some("both"),
            _ => None,
        };
        if hint.is_none() && slow.is_none() {
            return;
        }
        let local_id = state["local"]["id"].clone();
        let Some(peers) = state["peers"].as_array_mut() else { return };
        let other = |p: &Value| p["id"] != local_id && p["online"] == json!(true);
        let at = peers
            .iter()
            .position(|p| other(p) && p["os"].as_str().is_some_and(|os| os.eq_ignore_ascii_case("macos")))
            .or_else(|| peers.iter().position(other));
        if let Some(at) = at {
            if let Some(hint) = hint {
                peers[at]["linkHint"] = json!(hint);
            }
            if let Some(direction) = slow {
                peers[at]["slowChannel"] = json!({"sinceMs": now_ms.saturating_sub(6_000), "direction": direction});
                peers[at]["link"]["transport"] = json!(if direction == "in" { "udp" } else { "tcp-fallback" });
            }
        }
    }

    #[test]
    fn slow_channel_mock_direction_and_live_transport_agree() {
        for (value, direction, transport) in [
            ("1", "out", "tcp-fallback"), ("out", "out", "tcp-fallback"),
            ("in", "in", "udp"), ("both", "both", "tcp-fallback"),
        ] {
            let mut state = json!({"local":{"id":1},"peers":[{"id":2,"online":true}]});
            mock_link(&mut state, None, Some(value), 20_000);
            assert_eq!(state["peers"][0]["slowChannel"], json!({"sinceMs":14000,"direction":direction}));
            assert_eq!(state["peers"][0]["link"]["transport"], transport);
        }
        for value in ["0", "", "IN", "unknown"] {
            let mut state = demo();
            mock_link(&mut state, None, Some(value), 20_000);
            assert_eq!(state, demo());
        }
    }

    #[test]
    fn slow_channel_mock_marks_one_online_remote_and_preserves_the_default_demo() {
        let mut state = demo();
        mock_link(&mut state, None, None, 20_000);
        mock_link(&mut state, None, Some("0"), 20_000);
        assert_eq!(state, demo());

        let mut state = json!({"local":{"id":1},"peers":[
            {"id":1,"online":true,"os":"macos"},
            {"id":2,"online":false,"os":"macos"},
            {"id":3,"online":true},
            {"id":4,"online":true,"os":"macos","link":{"rttMs":7}}
        ]});
        let before = state.clone();
        mock_link(&mut state, Some("peerAwdl"), Some("1"), 20_000);
        let peers = state["peers"].as_array().unwrap();
        assert_eq!(&peers[..3], &before["peers"].as_array().unwrap()[..3]);
        assert_eq!(peers[3]["linkHint"], "peerAwdl");
        assert_eq!(peers[3]["link"], json!({"rttMs":7,"transport":"tcp-fallback"}));
        assert_eq!(peers[3]["slowChannel"], json!({"sinceMs":14_000,"direction":"out"}));

        let mut state = before;
        state["peers"][3]["online"] = json!(false);
        mock_link(&mut state, None, Some("1"), 20_000);
        assert_eq!(state["peers"][2]["link"]["transport"], "tcp-fallback");
        assert_eq!(state["peers"][2]["slowChannel"]["sinceMs"], 14_000);
        assert!(state["peers"][2].get("linkHint").is_none());
    }

    fn sample_clips() -> Vec<Value> {
        serde_json::from_str(include_str!("mock-clipboard.json")).expect("valid sample clips")
    }

    impl Bridge {
        pub fn start() -> Reply<Self> {
            // A complete mock snapshot can also reproduce offline, permission and device errors.
            let fixture = std::env::var_os("SEAM_MOCK_SNAPSHOT");
            let mut state = match &fixture {
                Some(path) => serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?,
                None => demo(),
            };
            if fixture.is_none() && cfg!(target_os = "macos") {
                let local = state["peers"][1].clone();
                state["local"] = json!({"id":local["id"],"name":local["name"],"os":local["os"]});
                state["space"]["ownerId"] = local["id"].clone();
                state["peers"][0]["latencyMs"] = json!(1);
                state["peers"][1]["latencyMs"] = Value::Null;
                state["audio"]["state"] = json!("waiting");
                state["audio"]["latencyMs"] = Value::Null;
            }
            let local_id = &state["local"]["id"];
            if let Some(peer) = state["peers"]
                .as_array()
                .and_then(|peers| peers.iter().find(|p| p["id"] == *local_id))
            {
                state["local"] = peer.clone();
            }
            // `SEAM_MOCK_LINK_HINT=peerAwdl` (or `localAwdl`, `peerUnstable`, `localUnstable`,
            // `unstable`) puts that hint on a connected computer, a Mac when there is one, so
            // its connection popover can be looked at.
            // SEAM_MOCK_SLOW_CHANNEL=1 shows six seconds of fallback on that same peer.
            mock_link(
                &mut state,
                std::env::var("SEAM_MOCK_LINK_HINT").ok().as_deref(),
                std::env::var("SEAM_MOCK_SLOW_CHANNEL").ok().as_deref(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default().as_millis() as u64,
            );
            let (changes, rx) = mpsc::channel();
            // Install the receiver during setup, before the webview sends any commands.
            Ok(Self {
                saved_demo: Mutex::new(state.clone()),
                state: Mutex::new(state),
                changes,
                demo_password: Mutex::new(None),
                owner_password: Mutex::new(None),
                clips: Mutex::new(sample_clips()),
                receiver: Mutex::new(Some(rx)),
            })
        }

        pub fn listen(&self, _app: AppHandle, mut changed: impl FnMut(Option<String>) + Send + 'static) {
            let rx = self
                .receiver
                .lock()
                .unwrap()
                .take()
                .expect("one desktop subscriber");
            std::thread::spawn(move || {
                for () in rx {
                    changed(None);
                }
            });
        }

        pub fn snapshot(&self) -> Reply<Value> {
            let mut state = self.state.lock().unwrap().clone();
            // What the real engine works out: the jump hotkeys' numbering and their defaults.
            if let Ok(layout) = serde_json::from_value::<seam_core::Layout>(state["layout"].clone()) {
                state["jumpOrder"] = json!(seam_core::hotkeys::jump_order(&layout));
            }
            state["options"]["hotkeys"] = json!(Self::hotkeys(&state));
            Ok(state)
        }

        fn hotkeys(state: &Value) -> seam_core::hotkeys::Hotkeys {
            serde_json::from_value(state["options"]["hotkeys"].clone()).unwrap_or_default()
        }

        pub fn set_hotkey(&self, action: &str, chord: Option<&str>) -> Reply<()> {
            let action: seam_core::hotkeys::HotkeyAction =
                action.parse().map_err(|_| "hotkey:unknown".to_string())?;
            let chord = match chord {
                Some(text) => Some(text.parse::<seam_core::hotkeys::Chord>().map_err(|e| e.to_string())?),
                None => None,
            };
            self.edit(|s| {
                let mut hotkeys = Self::hotkeys(s);
                hotkeys.assign(action, chord).map_err(|e| e.to_string())?;
                s["options"]["hotkeys"] = json!(hotkeys);
                Ok(())
            })
        }

        pub fn reset_hotkey(&self, action: Option<&str>) -> Reply<()> {
            let action = match action {
                Some(text) => Some(
                    text.parse::<seam_core::hotkeys::HotkeyAction>()
                        .map_err(|_| "hotkey:unknown".to_string())?,
                ),
                None => None,
            };
            self.edit(|s| {
                let mut hotkeys = Self::hotkeys(s);
                match action {
                    Some(action) => hotkeys.reset(action).map_err(|e| e.to_string())?,
                    None => hotkeys = Default::default(),
                }
                s["options"]["hotkeys"] = json!(hotkeys);
                Ok(())
            })
        }

        pub fn record_hotkeys(&self, _recording: bool) {}

        pub fn clipboard_history(&self) -> Reply<Value> {
            let on = self.state.lock().unwrap()["options"]["clipboardHistory"] == json!(true);
            Ok(if on { json!(*self.clips.lock().unwrap()) } else { json!([]) })
        }

        pub fn restore_clipboard_item(&self, id: u64) -> Reply<()> {
            let mut clips = self.clips.lock().unwrap();
            let at = clips.iter().position(|clip| clip["id"] == json!(id));
            let mut clip = clips.remove(at.ok_or("This item is no longer in the history.")?);
            clip["ageMs"] = json!(0);
            clips.insert(0, clip);
            Ok(())
        }

        pub fn remove_clipboard_item(&self, id: u64) {
            self.clips.lock().unwrap().retain(|clip| clip["id"] != json!(id));
        }

        pub fn clear_clipboard_history(&self) {
            self.clips.lock().unwrap().clear();
        }

        pub fn set_stay(&self, on: bool) -> Reply<()> {
            self.edit(|s| {
                s["stay"] = if on { json!({"host": s["activeHost"], "auto": false}) } else { Value::Null };
                Ok(())
            })
        }

        fn edit<T>(&self, f: impl FnOnce(&mut Value) -> Reply<T>) -> Reply<T> {
            let mut state = self.state.lock().unwrap();
            let result = f(&mut state)?;
            let _ = self.changes.send(());
            Ok(result)
        }

        fn only_local(state: &mut Value) {
            let id = state["local"]["id"].clone();
            state["peers"]
                .as_array_mut()
                .unwrap()
                .retain(|p| p["id"] == id);
            state["layout"]["placements"]
                .as_array_mut()
                .unwrap()
                .retain(|p| p["host"] == id);
            state["layout"]["version"] = json!(1);
            state["layout"]["updatedBy"] = id.clone();
            state["activeHost"] = id;
            state["audio"]["outputHost"] = Value::Null;
            state["audio"]["state"] = json!("off");
            state["audio"]["sources"] = json!([]);
            state["audio"]["latencyMs"] = Value::Null;
            state["transfers"] = json!([]);
        }

        fn fresh_code() -> String {
            const SYMBOLS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
            let raw: String = uuid::Uuid::new_v4().as_bytes()[..10]
                .iter()
                .map(|b| SYMBOLS[(b & 31) as usize] as char)
                .collect();
            format!("{}-{}-{}", &raw[..4], &raw[4..8], &raw[8..])
        }

        pub fn create(&self, name: &str, password: Option<String>) -> Reply<String> {
            let code = Self::fresh_code();
            *self.owner_password.lock().unwrap() = password.clone();
            self.edit(|s| {
                Self::only_local(s);
                let local = &s["local"];
                s["space"] = json!({"name":name,"code":code,"isOwner":true,"ownerId":local["id"],
                    "allowJoins":true,"hasPassword":password.is_some(),
                    "members":[{"hostId":local["id"],"name":local["name"],"os":local["os"],"online":true}]});
                Ok(code)
            })
        }

        pub fn join(
            &self,
            code: &str,
            password: Option<String>,
            _seeds: &[std::net::SocketAddr],
        ) -> Reply<()> {
            self.edit(|s| {
                let mut next = self.saved_demo.lock().unwrap().clone();
                let normalize = |v: &str| v.replace(['-', ' '], "").to_ascii_uppercase();
                if normalize(code) != "K7QF2M9XHD" {
                    return Err("spaceNotFound".into());
                }
                if password != *self.demo_password.lock().unwrap() {
                    return Err("wrongPassword".into());
                }
                if next["space"]["allowJoins"] != true {
                    return Err("joinsClosed".into());
                }
                let local_peer = if cfg!(target_os = "macos") { 1 } else { 0 };
                let owner_peer = 1 - local_peer;
                let owner = next["peers"][owner_peer]["id"].clone();
                if !next["peers"][owner_peer]["online"]
                    .as_bool()
                    .unwrap_or(false)
                {
                    return Err("ownerOffline".into());
                }
                *self.owner_password.lock().unwrap() = None;
                next["space"]["ownerId"] = owner;
                next["space"]["isOwner"] = json!(false);
                next["local"] = s["local"].clone();
                next["options"] = s["options"].clone();
                *s = next;
                Ok(())
            })
        }

        pub fn cancel_join(&self) {}

        pub fn leave(&self) -> Reply<()> {
            self.edit(|s| {
                if s["space"]["code"] == "K7QF-2M9X-HD" {
                    *self.saved_demo.lock().unwrap() = s.clone();
                }
                s["space"] = Value::Null;
                s["transfers"] = json!([]);
                Self::only_local(s);
                Ok(())
            })
        }

        fn owner_edit(&self, edit: impl FnOnce(&mut Value) -> Reply<()>) -> Reply<()> {
            self.edit(|s| {
                if s["space"]["isOwner"] != true {
                    return Err("Owner required".into());
                }
                edit(s)
            })
        }

        pub fn allow(&self, allow: bool) -> Reply<()> {
            self.owner_edit(|s| {
                s["space"]["allowJoins"] = json!(allow);
                s["joinsClosedByRemoval"] = json!(false);
                s["joinsAutoClosed"] = Value::Null;
                Ok(())
            })
        }

        /// As in the engine: a new code, same password, members untouched.
        pub fn new_code(&self) -> Reply<String> {
            let code = Self::fresh_code();
            self.owner_edit(|s| {
                s["space"]["code"] = json!(code);
                s["codeAdvice"] = Value::Null;
                Ok(())
            })?;
            Ok(code)
        }

        pub fn dismiss_code_advice(&self) -> Reply<()> {
            self.edit(|s| {
                s["codeAdvice"] = Value::Null;
                Ok(())
            })
        }

        pub fn password(&self, password: Option<String>) -> Reply<()> {
            self.owner_edit(|s| {
                s["space"]["hasPassword"] = json!(password.is_some());
                *self.owner_password.lock().unwrap() = password.clone();
                if s["space"]["code"] == "K7QF-2M9X-HD" {
                    *self.demo_password.lock().unwrap() = password;
                }
                Ok(())
            })
        }

        pub fn space_password(&self) -> Reply<Option<String>> {
            let state = self.state.lock().unwrap();
            if state["space"]["isOwner"] != true {
                return Err("Only the computer that created the space can see its password".into());
            }
            if state["space"]["hasPassword"] != true {
                return Ok(None);
            }
            Ok(self.owner_password.lock().unwrap().clone())
        }

        pub fn remove(&self, id: uuid::Uuid) -> Reply<()> {
            self.owner_edit(|s| {
                let id = json!(id);
                if id == s["local"]["id"] {
                    return Err("Cannot remove owner".into());
                }
                for (key, field) in [("peers", "id"), ("transfers", "peer")] {
                    s[key].as_array_mut().unwrap().retain(|v| v[field] != id);
                }
                s["space"]["members"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|v| v["hostId"] != id);
                s["layout"]["placements"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|v| v["host"] != id);
                s["layout"]["version"] = json!(s["layout"]["version"].as_u64().unwrap() + 1);
                if s["activeHost"] == id {
                    s["activeHost"] = s["local"]["id"].clone();
                }
                // As in the engine: removing a computer closes the space to new ones and
                // makes a new join code.
                s["space"]["allowJoins"] = json!(false);
                s["joinsClosedByRemoval"] = json!(true);
                s["space"]["code"] = json!(Self::fresh_code());
                Ok(())
            })
        }

        pub fn connect(&self, addr: &str) -> Reply<()> {
            if addr.trim().is_empty() {
                return Err("Can't reach address".into());
            }
            self.edit(|s| {
                if s["space"].is_null() {
                    return Err("No space".into());
                }
                let fixture = demo();
                let peer = fixture["peers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| p["id"] != s["local"]["id"])
                    .unwrap();
                let id = &peer["id"];
                if !s["peers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["id"] == *id)
                {
                    let member = fixture["space"]["members"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|m| m["hostId"] == *id)
                        .unwrap();
                    s["space"]["members"]
                        .as_array_mut()
                        .unwrap()
                        .push(member.clone());
                    s["peers"].as_array_mut().unwrap().push(peer.clone());
                    s["layout"]["placements"].as_array_mut().unwrap().extend(
                        fixture["layout"]["placements"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|p| p["host"] == *id)
                            .cloned(),
                    );
                    s["layout"]["version"] = json!(s["layout"]["version"].as_u64().unwrap() + 1);
                }
                Ok(())
            })
        }

        pub fn cancel_transfer(&self, id: Option<&str>) -> Reply<()> {
            self.edit(|s| {
                if let Some(rows) = s["transfers"].as_array_mut() {
                    for row in rows {
                        if matches!(row["state"].as_str(), Some("queued" | "active"))
                            && id.is_none_or(|id| row["id"] == id)
                        {
                            row["state"] = json!("cancelled");
                        }
                    }
                }
                Ok(())
            })
        }

        pub fn dismiss(&self) -> Reply<()> {
            self.edit(|s| {
                s["notice"] = Value::Null;
                Ok(())
            })
        }

        pub fn apply(&self, value: Value) -> Reply<u64> {
            let mut layout = seam_core::snap_disconnected_hosts(decode_layout(value)?);
            if let Some(error) = seam_core::validate_layout(&layout).errors.first() {
                return Err(error.to_string());
            }
            self.edit(|s| {
                let current = decode_layout(s["layout"].clone())?;
                if layout.version != current.version {
                    return Err("Layout changed on another computer — review and Apply again".into());
                }
                if current.placements.len() != layout.placements.len()
                    || !current.placements.iter().all(|p| {
                        layout.placements.iter().any(|q| {
                            (q.host, q.display_id, q.w, q.h) == (p.host, p.display_id, p.w, p.h)
                        })
                    })
                {
                    return Err("Displays changed".into());
                }
                layout.version = current.version + 1;
                layout.updated_by =
                    serde_json::from_value(s["local"]["id"].clone()).map_err(|e| e.to_string())?;
                let local_id = layout.updated_by;
                let mut peers = s["peers"].clone();
                for peer in peers.as_array_mut().ok_or("Missing peers")? {
                    let host: seam_core::HostInfo = serde_json::from_value(peer.clone())
                        .map_err(|e| e.to_string())?;
                    let locked = layout.is_host_locked(host.id);
                    if locked && !seam_core::host_relative_arrangement_matches(&layout, &host) {
                        return Err(format!("Display arrangement is locked on {}", host.name));
                    }
                    if !locked && peer["online"] == true {
                        let positions = seam_core::host_relative_positions(&layout, &host)
                            .ok_or("Displays changed")?;
                        for (display, (_, x, y)) in peer["displays"].as_array_mut()
                            .ok_or("Missing displays")?.iter_mut().zip(positions) {
                            display["localX"] = json!(x);
                            display["localY"] = json!(y);
                        }
                    }
                    peer["lockArrangement"] = json!(locked);
                }
                if let Some(local) = peers.as_array().and_then(|ps| ps.iter().find(|p| p["id"] == json!(local_id))) {
                    s["local"]["displays"] = local["displays"].clone();
                }
                s["peers"] = peers;
                s["local"]["lockArrangement"] = json!(layout.is_host_locked(local_id));
                s["layout"] = serde_json::to_value(&layout).map_err(|e| e.to_string())?;
                s["arrangementNotice"] = Value::Null;
                Ok(layout.version)
            })
        }

        pub fn set_host_lock_arrangement(&self, host_id: uuid::Uuid, locked: bool) -> Reply<()> {
            self.edit(|s| {
                let mut layout = decode_layout(s["layout"].clone())?;
                layout.set_host_locked(host_id, locked);
                layout.version += 1;
                layout.updated_by =
                    serde_json::from_value(s["local"]["id"].clone()).map_err(|e| e.to_string())?;
                let local_id: uuid::Uuid =
                    serde_json::from_value(s["local"]["id"].clone()).map_err(|e| e.to_string())?;
                if host_id == local_id {
                    s["local"]["lockArrangement"] = json!(locked);
                }
                if let Some(peers) = s["peers"].as_array_mut() {
                    for p in peers {
                        if p["id"] == json!(host_id) {
                            p["lockArrangement"] = json!(locked);
                        }
                    }
                }
                s["layout"] = serde_json::to_value(layout).map_err(|e| e.to_string())?;
                Ok(())
            })
        }

        pub fn revert_layout(&self) -> Reply<Value> {
            Ok(self.state.lock().unwrap()["layout"].clone())
        }

        pub fn options(&self, mut options: Value) -> Reply<()> {
            self.edit(|s| {
                // The real history starts empty; here there is something to look at.
                if options["clipboardHistory"] != s["options"]["clipboardHistory"] {
                    *self.clips.lock().unwrap() = sample_clips();
                }
                // As in the engine: hotkeys change only through `set_hotkey`.
                options["hotkeys"] = s["options"]["hotkeys"].clone();
                options["fileDrag"] = json!(s["options"]["fileDrag"].as_bool().unwrap_or(false));
                if let Some(fields) = options.as_object_mut() {
                    fields.remove("file_drag");
                }
                s["options"] = options;
                Ok(())
            })
        }

        pub fn permissions(&self) -> Reply<()> {
            self.edit(|s| {
                s["permissions"]["accessibility"] = json!(true);
                s["permissions"]["inputMonitoring"] = json!(true);
                s["permissions"]["captureActive"] = json!(true);
                s["permissions"]["needsRestart"] = json!(false);
                Ok(())
            })
        }

        pub fn permission(&self, kind: &str) -> Reply<()> {
            self.edit(|s| {
                match kind {
                    "accessibility" => s["permissions"]["accessibility"] = json!(true),
                    "inputMonitoring" => s["permissions"]["inputMonitoring"] = json!(true),
                    other => return Err(format!("Unknown permission kind: {other}")),
                }
                if s["permissions"]["accessibility"] == true
                    && s["permissions"]["inputMonitoring"] == true
                {
                    s["permissions"]["captureActive"] = json!(true);
                    s["permissions"]["needsRestart"] = json!(false);
                }
                Ok(())
            })
        }

        pub fn set_app_window_focused(&self, _focused: bool) {}

        pub fn set_audio_output_host(&self, host: Option<uuid::Uuid>) -> Reply<()> {
            self.edit(|s| {
                s["audio"]["outputHost"] = json!(host);
                Self::update_audio(s);
                Ok(())
            })
        }

        fn update_audio(s: &mut Value) {
            let output = &s["audio"]["outputHost"];
            let sink = s["space"]["members"].as_array()
                .and_then(|members| members.iter().find(|m| m["hostId"] == *output));
            let state = if output.is_null() {
                "off"
            } else if *output == s["local"]["id"] {
                "waiting"
            } else if s["audio"]["sendEnabled"] != true {
                "off"
            } else if sink.is_some_and(|m| m["online"] == true) {
                "streaming"
            } else {
                "waiting"
            };
            s["audio"]["state"] = json!(state);
            s["audio"]["latencyMs"] = if state == "streaming" { json!(34) } else { Value::Null };
            s["audio"]["sources"] = json!([]);
            s["audio"]["error"] = Value::Null;
        }

        pub fn set_audio_send(&self, enabled: bool) -> Reply<()> {
            self.edit(|s| {
                s["audio"]["sendEnabled"] = json!(enabled);
                s["options"]["audioSendEnabled"] = json!(enabled);
                Self::update_audio(s);
                Ok(())
            })
        }

        pub fn request_audio_permission(&self) -> Reply<()> {
            self.edit(|s| {
                if s["audio"]["state"] == "permissionNeeded" {
                    s["audio"]["state"] = json!("streaming");
                }
                Ok(())
            })
        }

        pub fn restart_audio(&self) -> Reply<()> {
            let host = self.snapshot()?["audio"]["outputHost"].clone();
            self.set_audio_output_host(serde_json::from_value(host).map_err(|e| e.to_string())?)
        }

        pub fn shutdown(&self) {}
    }
}

#[cfg(feature = "real-engine")]
mod backend {
    use super::*;
    use seam_daemon::{Engine, EngineEvent, EventRecvError};

    pub struct Bridge(Engine);

    #[test]
    fn page_cannot_change_file_drag() {
        let dir = std::env::temp_dir().join(format!("seam-options-{}", uuid::Uuid::new_v4()));
        let (_, mut backend) = seam_daemon::mock::MockPlatform::new(Vec::new());
        backend.clipboard_downloads_dir = Some(dir.join("downloads"));
        let start = seam_daemon::EngineStartOptions {
            enable_mdns: false,
            host_name: Some("test".into()),
            ..Default::default()
        };
        let bridge = Bridge(Engine::start_with_backend(dir.clone(), backend, start).unwrap());
        let mut results = Vec::new();
        for stored in [false, true] {
            let mut opts = bridge.0.snapshot().options;
            opts.file_drag = stored;
            opts.clipboard_sync = !stored;
            bridge.0.set_options(opts);
            let mut page = bridge.0.snapshot().options;
            page.file_drag = !stored;
            page.clipboard_sync = stored;
            bridge.options(serde_json::to_value(page).unwrap()).unwrap();
            let saved = bridge.0.snapshot().options;
            results.push((saved.file_drag, bridge.0.file_drags().is_on(), saved.clipboard_sync));
        }
        bridge.0.shutdown();
        drop(bridge);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(results, [(false, false, false), (true, true, true)]);
    }

    impl Bridge {
        pub fn start() -> Reply<Self> {
            let dir = seam_daemon::default_config_dir();
            #[cfg(debug_assertions)]
            let dir = std::env::var_os("SEAM_DEBUG_CONFIG_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or(dir);
            Engine::start(dir).map(Self).map_err(|e| {
                match e.downcast_ref::<seam_daemon::ConfigDamaged>() {
                    Some(damaged) => damaged.user_message(),
                    None => format!("Seam could not start.\n\n{e:#}"),
                }
            })
        }

        pub fn listen(&self, app: AppHandle, mut changed: impl FnMut(Option<String>) + Send + 'static) {
            let mut events = self.0.subscribe();
            std::thread::Builder::new()
                .name("seam-ui-events".into())
                .spawn(move || loop {
                    match events.blocking_recv() {
                        Ok(EngineEvent::Error(msg)) => changed(Some(msg)),
                        Ok(EngineEvent::VersionMismatch { local, remote, host_id, message }) => {
                            let _ = app.emit("protocol-version-mismatch", serde_json::json!({
                                "local": local, "remote": remote, "hostId": host_id, "message": message
                            }));
                            changed(Some(message));
                        }
                        Ok(EngineEvent::LayoutApplyError { host, layout_version, message }) => {
                            let _ = app.emit("layout-apply-error", serde_json::json!({
                                "hostId": host, "layoutVersion": layout_version, "message": message
                            }));
                            changed(Some(message));
                        }
                        Ok(EngineEvent::Cue { code, host }) => {
                            let _ = app.emit("hotkey-cue", serde_json::json!({ "code": code, "hostId": host }));
                        }
                        // Without any content: the page asks for the list while it shows it.
                        Ok(EngineEvent::ClipboardHistoryChanged) => {
                            let _ = app.emit("clipboard-history", ());
                        }
                        Ok(EngineEvent::OpenClipboardHistory) => {
                            let shell = app.clone();
                            let _ = app.run_on_main_thread(move || {
                                crate::show_window(&shell);
                                let _ = shell.emit("clipboard-history-open", ());
                            });
                        }
                        Ok(
                            EngineEvent::SnapshotChanged
                            | EngineEvent::ActiveHostChanged
                            | EngineEvent::PeerDisconnected { .. },
                        ) => changed(None),
                        Err(EventRecvError::Lagged(_)) => changed(None),
                        Err(EventRecvError::Closed) => break,
                    }
                })
                .expect("spawn seam UI event listener");
        }

        pub fn snapshot(&self) -> Reply<Value> {
            serde_json::to_value(self.0.snapshot()).map_err(|e| e.to_string())
        }

        pub fn create(&self, name: &str, password: Option<String>) -> Reply<String> {
            self.0
                .create_space(name, password)
                .map_err(|e| e.to_string())
        }

        pub fn join(
            &self,
            code: &str,
            password: Option<String>,
            seeds: &[std::net::SocketAddr],
        ) -> Reply<()> {
            self.0
                .join_space_at(code, password, seeds)
                .map_err(|e| match e {
                    seam_daemon::JoinError::VersionMismatch { local, remote } if remote > local => {
                        "versionMismatch:remoteNewer".into()
                    }
                    other => other.to_string(),
                })
        }

        pub fn cancel_join(&self) {
            self.0.cancel_join();
        }

        pub fn allow(&self, allow: bool) -> Reply<()> {
            self.0.set_allow_joins(allow).map_err(|e| e.to_string())
        }

        pub fn remove(&self, id: uuid::Uuid) -> Reply<()> {
            self.0.remove_member(id).map_err(|e| e.to_string())
        }

        pub fn password(&self, password: Option<String>) -> Reply<()> {
            self.0.change_password(password).map_err(|e| e.to_string())
        }

        pub fn new_code(&self) -> Reply<String> {
            self.0.new_join_code().map_err(|e| e.to_string())
        }

        pub fn dismiss_code_advice(&self) -> Reply<()> {
            self.0.dismiss_code_advice();
            Ok(())
        }

        /// Owner-only. The engine refuses anyone else; the password is never logged here.
        pub fn space_password(&self) -> Reply<Option<String>> {
            self.0
                .space_password()
                .map(|password| password.map(|p| p.to_string()))
                .map_err(|e| e.to_string())
        }

        pub fn connect(&self, addr: &str) -> Reply<()> {
            self.0.connect_manual(addr).map_err(|e| e.to_string())
        }

        pub fn dismiss(&self) -> Reply<()> {
            self.0.dismiss_notice();
            Ok(())
        }

        pub fn cancel_transfer(&self, id: Option<&str>) -> Reply<()> {
            self.0.cancel_transfer(id);
            Ok(())
        }

        pub fn leave(&self) -> Reply<()> {
            self.0.leave_space();
            Ok(())
        }

        pub fn apply(&self, value: Value) -> Reply<u64> {
            let layout = decode_layout(value)?;
            let base = layout.version;
            self.0.commit_layout(layout, Some(base)).map_err(|e| e.to_string())
        }

        pub fn set_host_lock_arrangement(&self, host_id: uuid::Uuid, locked: bool) -> Reply<()> {
            self.0
                .set_host_lock_arrangement(host_id, locked)
                .map_err(|e| e.to_string())
        }

        pub fn revert_layout(&self) -> Reply<Value> {
            serde_json::to_value(self.0.revert_layout()).map_err(|e| e.to_string())
        }

        pub fn options(&self, value: Value) -> Reply<()> {
            let opts = serde_json::from_value(value).map_err(|e| e.to_string())?;
            // Preserve file_drag under the same lock that replaces the stored options.
            self.0.set_page_options(opts);
            Ok(())
        }

        pub fn set_hotkey(&self, action: &str, chord: Option<&str>) -> Reply<()> {
            self.0.set_hotkey(action, chord)
        }

        pub fn reset_hotkey(&self, action: Option<&str>) -> Reply<()> {
            self.0.reset_hotkey(action)
        }

        pub fn record_hotkeys(&self, recording: bool) {
            self.0.record_hotkeys(recording);
        }

        pub fn clipboard_history(&self) -> Reply<Value> {
            serde_json::to_value(self.0.clipboard_history()).map_err(|e| e.to_string())
        }

        pub fn restore_clipboard_item(&self, id: u64) -> Reply<()> {
            self.0.restore_clipboard_item(id).map_err(|e| e.to_string())
        }

        pub fn remove_clipboard_item(&self, id: u64) {
            self.0.remove_clipboard_item(id);
        }

        pub fn clear_clipboard_history(&self) {
            self.0.clear_clipboard_history();
        }

        pub fn set_stay(&self, on: bool) -> Reply<()> {
            self.0.set_stay(on)
        }

        pub fn permissions(&self) -> Reply<()> {
            self.0.request_permissions();
            Ok(())
        }

        pub fn permission(&self, kind: &str) -> Reply<()> {
            let parsed = match kind {
                "accessibility" => seam_daemon::PermissionKind::Accessibility,
                "inputMonitoring" => seam_daemon::PermissionKind::InputMonitoring,
                other => return Err(format!("Unknown permission kind: {other}")),
            };
            self.0.request_permission(parsed);
            Ok(())
        }

        pub fn set_app_window_focused(&self, focused: bool) {
            if !focused {
                // Settings cannot be waiting for a combination in a window that is not in front.
                self.0.record_hotkeys(false);
            }
            self.0.set_app_window_focused(focused);
        }

        pub fn set_audio_output_host(&self, host: Option<uuid::Uuid>) -> Reply<()> {
            self.0
                .set_audio_output_host(host)
                .map_err(|e| e.to_string())
        }

        pub fn set_audio_send(&self, enabled: bool) -> Reply<()> {
            self.0.set_audio_send(enabled);
            Ok(())
        }

        pub fn request_audio_permission(&self) -> Reply<()> {
            self.0.request_audio_permission();
            Ok(())
        }

        pub fn restart_audio(&self) -> Reply<()> {
            self.0.restart_audio();
            Ok(())
        }

        pub fn shutdown(&self) {
            self.0.shutdown();
        }
    }
}

#[cfg(not(any(feature = "real-engine", feature = "mock-engine")))]
compile_error!("Enable either mock-engine or real-engine");

pub fn snapshot_with_update(app: &AppHandle) -> Reply<Value> {
    let mut snap = app.state::<Bridge>().snapshot()?;
    if let Some(ctrl) = app.try_state::<crate::updater::UpdateController>() {
        let update_snap = ctrl.snapshot(&snap);
        snap["update"] = serde_json::to_value(update_snap).map_err(|e| e.to_string())?;
        if snap["notice"].is_null() && ctrl.has_updated_notice() {
            snap["notice"] = serde_json::json!("updated");
        }
    }
    Ok(snap)
}

pub fn emit_snapshot(app: &AppHandle) {
    if let Ok(snap) = snapshot_with_update(app) {
        if let Some(tray) = app.try_state::<crate::TrayController>() {
            tray.sync(app, &snap);
        }
        let _ = app.emit("snapshot", snap);
    }
}

#[tauri::command]
pub fn get_snapshot(app: AppHandle) -> Reply<Value> {
    snapshot_with_update(&app)
}

// The engine owns its own runtime. Run its synchronous calls outside Tauri's async
// worker threads so joining a space can wait for I/O without blocking the window.
async fn with_engine<T: Send + 'static>(
    app: AppHandle,
    operation: impl FnOnce(&Bridge) -> Reply<T> + Send + 'static,
) -> Reply<T> {
    tauri::async_runtime::spawn_blocking(move || operation(&app.state::<Bridge>()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn create_space(name: String, password: Option<String>, app: AppHandle) -> Reply<String> {
    with_engine(app, move |bridge| bridge.create(&name, password)).await
}

#[tauri::command]
pub async fn join_space(
    code: String,
    password: Option<String>,
    addr: Option<String>,
    app: AppHandle,
) -> Reply<()> {
    #[cfg(feature = "real-engine")]
    let seeds = match addr {
        Some(addr) => {
            seam_daemon::space::resolve_manual_addrs(&addr, seam_daemon::Options::default().port)
                .await
                .map_err(|_| "Can't reach address".to_string())?
        }
        None => Vec::new(),
    };
    #[cfg(not(feature = "real-engine"))]
    let seeds = {
        let _ = addr;
        Vec::new()
    };
    with_engine(app, move |bridge| bridge.join(&code, password, &seeds)).await
}

// Not routed through `with_engine`: it has to get through while the join itself is running.
#[tauri::command]
pub fn cancel_join(app: AppHandle) {
    app.state::<Bridge>().cancel_join();
}

#[tauri::command]
pub async fn set_allow_joins(allow: bool, app: AppHandle) -> Reply<()> {
    with_engine(app, move |b| b.allow(allow)).await
}

#[tauri::command]
pub async fn remove_member(host_id: uuid::Uuid, app: AppHandle) -> Reply<()> {
    with_engine(app, move |b| b.remove(host_id)).await
}

#[tauri::command]
pub async fn change_password(password: Option<String>, app: AppHandle) -> Reply<()> {
    with_engine(app, move |b| b.password(password)).await
}

/// Owner only: replace the join code, keeping the password and every member.
#[tauri::command]
pub async fn new_join_code(app: AppHandle) -> Reply<String> {
    with_engine(app, |b| b.new_code()).await
}

/// Owner only: stop recommending a new join code.
#[tauri::command]
pub async fn dismiss_code_advice(app: AppHandle) -> Reply<()> {
    with_engine(app, |b| b.dismiss_code_advice()).await
}

/// The current Space password, for the owner's "Show" and "Copy" buttons. `null` when there is
/// none to show; an error for a computer that does not own the Space.
#[tauri::command]
pub async fn get_space_password(app: AppHandle) -> Reply<Option<String>> {
    with_engine(app, |b| b.space_password()).await
}

#[tauri::command]
pub async fn connect_manual(addr: String, app: AppHandle) -> Reply<()> {
    with_engine(app, move |b| b.connect(&addr)).await
}

#[tauri::command]
pub async fn cancel_transfer(id: Option<String>, app: AppHandle) -> Reply<()> {
    with_engine(app, move |b| b.cancel_transfer(id.as_deref())).await
}

#[tauri::command]
pub async fn dismiss_notice(app: AppHandle) -> Reply<()> {
    if let Some(ctrl) = app.try_state::<crate::updater::UpdateController>() {
        ctrl.dismiss_updated_notice();
    }
    with_engine(app.clone(), Bridge::dismiss).await?;
    emit_snapshot(&app);
    Ok(())
}

#[tauri::command]
pub async fn leave_space(app: AppHandle) -> Reply<()> {
    with_engine(app, Bridge::leave).await
}

#[tauri::command]
pub async fn apply_layout(layout: Value, return_version: Option<bool>, app: AppHandle) -> Reply<Option<u64>> {
    let version = with_engine(app, move |bridge| bridge.apply(layout)).await?;
    Ok(return_version.unwrap_or(false).then_some(version))
}

#[tauri::command]
pub fn move_display(
    layout: Value,
    host_id: uuid::Uuid,
    display_id: u32,
    gx: i32,
    gy: i32,
    snap: Option<bool>,
) -> Reply<Value> {
    let parsed = decode_layout(layout)?;
    let (final_gx, final_gy) = if snap.unwrap_or(true) {
        seam_core::snap_display(
            &parsed,
            seam_core::DisplayRef::new(host_id, display_id),
            (gx, gy),
        )
    } else {
        (gx, gy)
    };
    let updated = seam_core::move_display(&parsed, host_id, display_id, final_gx, final_gy)
        .ok_or_else(|| format!("Display ({host_id}, {display_id}) not found in layout"))?;
    serde_json::to_value(updated).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn snap_host_displays(layout: Value, host_id: uuid::Uuid) -> Reply<Value> {
    let parsed = decode_layout(layout)?;
    let snapped = seam_core::snap_host_displays(&parsed, host_id);
    for error in seam_core::validate_layout(&snapped).errors {
        if matches!(&error, seam_core::LayoutError::Overlap { a, b } if a.host == host_id || b.host == host_id) {
            return Err(error.to_string());
        }
    }
    if !seam_core::is_host_arrangement_valid(&snapped, host_id) {
        return Err("Could not connect these displays without overlapping another display".into());
    }
    serde_json::to_value(snapped).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn validate_layout(layout: Value) -> Reply<Value> {
    let parsed = decode_layout(layout)?;
    let report = seam_core::validate_layout(&parsed);
    serde_json::to_value(serde_json::json!({
        "valid": report.is_valid(),
        "errors": report.errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "warnings": report.warnings.iter().map(ToString::to_string).collect::<Vec<_>>(),
    }))
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_host_lock_arrangement(
    host_id: uuid::Uuid,
    locked: bool,
    app: AppHandle,
) -> Reply<()> {
    with_engine(app, move |bridge| {
        bridge.set_host_lock_arrangement(host_id, locked)
    })
    .await
}

#[tauri::command]
pub async fn revert_layout(app: AppHandle) -> Reply<Value> {
    with_engine(app, Bridge::revert_layout).await
}

/// The list behind "See the shortcuts": the table the engine translates with, as the UI shows it.
#[tauri::command]
pub fn get_shortcuts() -> Reply<Value> {
    serde_json::to_value(seam_core::shortcuts::describe()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_options(options: Value, app: AppHandle) -> Reply<()> {
    #[cfg(feature = "real-engine")]
    {
        let opts: seam_daemon::Options =
            serde_json::from_value(options.clone()).map_err(|e| e.to_string())?;
        sync_autostart(&app, opts.start_at_login)?;
    }
    with_engine(app, move |bridge| bridge.options(options)).await
}

/// Give one of Seam's hotkeys a combination (`chord`), or none. The error is a code the page
/// turns into a sentence.
#[tauri::command]
pub async fn set_hotkey(action: String, chord: Option<String>, app: AppHandle) -> Reply<()> {
    with_engine(app, move |bridge| bridge.set_hotkey(&action, chord.as_deref())).await
}

/// Give one hotkey its default combination again, or all of them when `action` is absent.
#[tauri::command]
pub async fn reset_hotkey(action: Option<String>, app: AppHandle) -> Reply<()> {
    with_engine(app, move |bridge| bridge.reset_hotkey(action.as_deref())).await
}

/// Settings waits for a new combination: no hotkey fires meanwhile.
#[tauri::command]
pub fn record_hotkeys(recording: bool, bridge: State<'_, Bridge>) {
    bridge.record_hotkeys(recording);
}

/// What this computer's clipboard held lately. Asked for while the list is on screen, and never
/// part of the snapshot.
#[tauri::command]
pub async fn clipboard_history(app: AppHandle) -> Reply<Value> {
    with_engine(app, Bridge::clipboard_history).await
}

/// Put an item of the history back on this computer's clipboard.
#[tauri::command]
pub async fn restore_clipboard_item(id: u64, app: AppHandle) -> Reply<()> {
    with_engine(app, move |bridge| bridge.restore_clipboard_item(id)).await
}

#[tauri::command]
pub async fn remove_clipboard_item(id: u64, app: AppHandle) -> Reply<()> {
    with_engine(app, move |bridge| {
        bridge.remove_clipboard_item(id);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn clear_clipboard_history(app: AppHandle) -> Reply<()> {
    with_engine(app, |bridge| {
        bridge.clear_clipboard_history();
        Ok(())
    })
    .await
}

/// "Stay here" on or off for the computer the cursor is on.
#[tauri::command]
pub async fn set_stay(on: bool, app: AppHandle) -> Reply<()> {
    with_engine(app, move |bridge| bridge.set_stay(on)).await
}

/// The tray's "Stay here": turn it over, and say why when it cannot be done.
pub fn toggle_stay(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let result = with_engine(app.clone(), |bridge| {
            let on = bridge.snapshot()?["stay"].is_null();
            bridge.set_stay(on)
        })
        .await;
        if let Err(code) = result {
            let _ = app.emit("hotkey-cue", serde_json::json!({ "code": code }));
        }
        // The menu item ticks itself on a click: bring it back to what is true.
        emit_snapshot(&app);
    });
}

/// Saves the update channel with the rest of this computer's options. Called by the updater,
/// which owns the rule for when the channel may change.
pub async fn save_update_channel(app: &AppHandle, channel: &'static str) -> Reply<()> {
    with_engine(app.clone(), move |bridge| {
        let mut options = bridge.snapshot()?["options"].take();
        if !options.is_object() {
            return Err("Settings are not available".into());
        }
        options["updateChannel"] = serde_json::json!(channel);
        bridge.options(options)
    })
    .await
}

#[tauri::command]
pub fn request_permissions(app: AppHandle, bridge: State<'_, Bridge>) -> Reply<()> {
    bridge.permissions()?;
    app.emit("snapshot", snapshot_with_update(&app)?)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn request_permission(kind: String, app: AppHandle) -> Reply<()> {
    let app_for_emit = app.clone();
    with_engine(app, move |bridge| bridge.permission(&kind)).await?;
    let snap = snapshot_with_update(&app_for_emit)?;
    app_for_emit
        .emit("snapshot", snap)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn relaunch_app(app: AppHandle) -> Reply<()> {
    if let Some(bridge) = app.try_state::<Bridge>() {
        bridge.shutdown();
    }
    app.restart();
}

#[tauri::command]
pub async fn set_audio_output_host(host: Option<uuid::Uuid>, app: AppHandle) -> Reply<()> {
    with_engine(app, move |bridge| bridge.set_audio_output_host(host)).await
}

#[tauri::command]
pub async fn set_audio_send(enabled: bool, app: AppHandle) -> Reply<()> {
    with_engine(app, move |bridge| bridge.set_audio_send(enabled)).await
}

#[tauri::command]
pub async fn request_audio_permission(app: AppHandle) -> Reply<()> {
    with_engine(app, Bridge::request_audio_permission).await
}

#[tauri::command]
pub async fn restart_audio(app: AppHandle) -> Reply<()> {
    with_engine(app, Bridge::restart_audio).await
}

#[cfg(feature = "real-engine")]
fn sync_autostart(app: &AppHandle, enabled: bool) -> Reply<()> {
    use tauri_plugin_autostart::ManagerExt;
    let login = app.autolaunch();
    if login.is_enabled().map_err(|e| e.to_string())? != enabled {
        if enabled {
            login.enable()
        } else {
            login.disable()
        }
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn attach(app: &AppHandle, startup: &crate::updater::StartupUpdateEffect) -> Reply<()> {
    let backend = Bridge::start()?;
    let initial_snapshot = backend.snapshot()?;
    #[cfg(feature = "real-engine")]
    if let Err(err) = sync_autostart(app, initial_snapshot["options"]["startAtLogin"] == true) {
        eprintln!("Could not update Seam login item: {err}");
    }
    #[cfg(feature = "real-engine")]
    let updater = crate::updater::UpdateController::new(
        app,
        startup,
        crate::updater::UpdateChannel::from_snapshot(&initial_snapshot),
    );
    #[cfg(all(feature = "mock-engine", not(feature = "real-engine")))]
    let updater = {
        let _ = startup;
        crate::updater::UpdateController::new_mock(app, &initial_snapshot)
    };
    app.manage(backend);
    app.manage(updater);
    app.state::<crate::updater::UpdateController>()
        .start_background_checks(app.clone());
    let handle = app.clone();
    let update = move |error: Option<String>| {
        let result = snapshot_with_update(&handle);
        match result {
            Ok(snapshot) => {
                if let Some(tray) = handle.try_state::<crate::TrayController>() {
                    tray.sync(&handle, &snapshot);
                }
                let _ = handle.emit("snapshot", snapshot);
            }
            Err(msg) => {
                let _ = handle.emit("engine-error", msg);
            }
        }
        if let Some(msg) = error {
            let _ = handle.emit("engine-error", msg);
        }
    };
    update(None);
    app.state::<Bridge>().listen(app.clone(), update);
    Ok(())
}
