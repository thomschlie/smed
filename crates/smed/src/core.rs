//! The device state smed keeps: keys down, the rotation lock and its LED. Pure logic: reports
//! and the time go in, messages for clients and output reports for the device come out.
//!
//! The device reports every key from key-down until release (init.rs switches its own long-press
//! detection off); smed tells short from long presses here, for the keys in [`TIMED_KEYS`].

use std::time::{Duration, Instant};

use smed_client::{LOCK_KEY_ID, Press, ServerMessage, key_name};

use crate::config::KeySettings;
use crate::protocol::{REPORT_LED, Report, decode};

/// Something to do after a report or a request.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Send to every client.
    Send(ServerMessage),
    /// Write this output report to the device.
    Output(Vec<u8>),
}

/// LED bit 0: always set by 3DxWare (meaning open, docs/protocol.md).
const LED_BASE: u8 = 0x01;
/// LED bit 1: the rotation-lock LED by the Lock key.
const LED_LOCK: u8 = 0x02;

/// The keys with a long press, the same as 3DxWare's: T, R, F, Roll, ISO, 1-12, V1-V3. Every
/// other key is short and goes out as it is pressed and released.
const TIMED_KEYS: [u8; 20] = [
    3, 5, 6, 9, 11, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 77, 78, 103, 104, 105,
];

/// Alt, Shift, Ctrl: they stay down for clients until the keys pressed with them are decided.
const MODIFIER_KEYS: [u8; 3] = [24, 25, 26];

/// How long a short press stays down for clients: its `down` goes out at release, so its `up`
/// needs a time of its own.
const SHORT_PRESS: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub struct Core {
    lock: bool,
    /// How long a key of [`TIMED_KEYS`] is held to be a long press.
    long_press: Duration,
    /// The keys down on the device or for clients, in the order they were pressed.
    keys: Vec<Key>,
}

#[derive(Debug)]
struct Key {
    id: u8,
    state: KeyState,
}

#[derive(Debug)]
enum KeyState {
    /// Down, for clients too, as a short press.
    Down,
    /// Down, not yet short or long; clients do not know of it. `modifiers` were down when it was
    /// pressed.
    Undecided { since: Instant, modifiers: Vec<u8> },
    /// Down, for clients too, as a long press.
    Long,
    /// Released after a short press; clients get the `up` at `until`.
    Tapped { until: Instant },
    /// A modifier released while a key pressed with it is undecided; clients get the `up` right
    /// after that key's `down`.
    Withheld,
}

impl KeyState {
    fn is_down_on_device(&self) -> bool {
        matches!(self, Self::Down | Self::Undecided { .. } | Self::Long)
    }
}

impl Default for Core {
    fn default() -> Self {
        Self::new(KeySettings::default().long_press())
    }
}

impl Core {
    pub fn new(long_press: Duration) -> Self {
        Self {
            lock: false,
            long_press,
            keys: Vec::new(),
        }
    }

    pub fn lock(&self) -> bool {
        self.lock
    }

    /// The LED output report for the current lock state.
    pub fn led_report(&self) -> Vec<u8> {
        let lock = if self.lock { LED_LOCK } else { 0 };
        vec![REPORT_LED, LED_BASE | lock]
    }

    /// One input report from the device, read at `now`.
    pub fn on_report(&mut self, bytes: &[u8], now: Instant) -> Vec<Action> {
        let mut actions = self.tick(now);
        match decode(bytes) {
            Some(Report::Motion { t, r }) => {
                let r = if self.lock { [0; 3] } else { r };
                actions.push(Action::Send(ServerMessage::Motion { t, r }));
            }
            Some(Report::Keys(ids)) => self.on_keys(ids, now, &mut actions),
            Some(Report::LegacyKeys(_) | Report::Other(_)) | None => {}
        }
        actions
    }

    /// When [`Core::tick`] has something to do next, if no report comes before.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.keys.iter().filter_map(|key| self.deadline(key)).min()
    }

    /// What is due by `now`: keys held long enough become long presses, short presses go up.
    pub fn tick(&mut self, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        while let Some(due) = self.next_deadline().filter(|&at| at <= now) {
            let Some(at) = self
                .keys
                .iter()
                .position(|key| self.deadline(key) == Some(due))
            else {
                break;
            };
            let id = self.keys[at].id;
            if matches!(self.keys[at].state, KeyState::Undecided { .. }) {
                self.keys[at].state = KeyState::Long;
                actions.push(event(id, Press::Long, true));
                self.release_modifiers(&mut actions);
            } else {
                self.keys.remove(at);
                actions.push(event(id, Press::Short, false));
            }
        }
        actions
    }

    /// Switches the rotation lock; nothing happens when it already is `on`.
    pub fn set_lock(&mut self, on: bool) -> Vec<Action> {
        if self.lock == on {
            return Vec::new();
        }
        self.lock = on;
        vec![
            Action::Output(self.led_report()),
            Action::Send(ServerMessage::Lock { on }),
        ]
    }

    /// The device went away: every key clients know as down goes up, an undecided press is
    /// dropped. The lock stays.
    pub fn device_gone(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.keys)
            .into_iter()
            .filter_map(|key| match key.state {
                KeyState::Undecided { .. } => None,
                KeyState::Long => Some(event(key.id, Press::Long, false)),
                KeyState::Down | KeyState::Tapped { .. } | KeyState::Withheld => {
                    Some(event(key.id, Press::Short, false))
                }
            })
            .collect()
    }

    fn deadline(&self, key: &Key) -> Option<Instant> {
        match key.state {
            KeyState::Undecided { since, .. } => Some(since + self.long_press),
            KeyState::Tapped { until } => Some(until),
            KeyState::Down | KeyState::Long | KeyState::Withheld => None,
        }
    }

    /// The keys now down on the device: first those gone, then the new ones, modifiers first, so
    /// that a key in the same report counts as pressed with them.
    fn on_keys(&mut self, mut now_down: Vec<u8>, now: Instant, actions: &mut Vec<Action>) {
        let before: Vec<u8> = self
            .keys
            .iter()
            .filter(|key| key.state.is_down_on_device())
            .map(|key| key.id)
            .collect();
        for &id in before.iter().filter(|id| !now_down.contains(id)) {
            self.released(id, now, actions);
        }
        now_down.sort_by_key(|id| !MODIFIER_KEYS.contains(id));
        for &id in now_down.iter().filter(|id| !before.contains(id)) {
            self.pressed(id, now, actions);
        }
    }

    fn pressed(&mut self, id: u8, now: Instant, actions: &mut Vec<Action>) {
        // Its last press is still down for clients: that one ends here.
        if let Some(at) = self.keys.iter().position(|key| key.id == id) {
            self.keys.remove(at);
            actions.push(event(id, Press::Short, false));
        }
        if TIMED_KEYS.contains(&id) {
            let modifiers = self
                .keys
                .iter()
                .filter(|key| MODIFIER_KEYS.contains(&key.id) && key.state.is_down_on_device())
                .map(|key| key.id)
                .collect();
            let since = now;
            self.keys.push(Key {
                id,
                state: KeyState::Undecided { since, modifiers },
            });
            return;
        }
        self.keys.push(Key {
            id,
            state: KeyState::Down,
        });
        actions.push(event(id, Press::Short, true));
        if id == LOCK_KEY_ID {
            actions.extend(self.set_lock(!self.lock));
        }
    }

    fn released(&mut self, id: u8, now: Instant, actions: &mut Vec<Action>) {
        let awaited = self.is_awaited(id);
        let Some(at) = self.keys.iter().position(|key| key.id == id) else {
            return;
        };
        match self.keys[at].state {
            KeyState::Undecided { .. } => {
                self.keys[at].state = KeyState::Tapped {
                    until: now + SHORT_PRESS,
                };
                actions.push(event(id, Press::Short, true));
                self.release_modifiers(actions);
            }
            KeyState::Down if awaited => self.keys[at].state = KeyState::Withheld,
            KeyState::Down => {
                self.keys.remove(at);
                actions.push(event(id, Press::Short, false));
            }
            KeyState::Long => {
                self.keys.remove(at);
                actions.push(event(id, Press::Long, false));
            }
            KeyState::Tapped { .. } | KeyState::Withheld => {}
        }
    }

    /// Whether a key pressed while the modifier `id` was down is still undecided.
    fn is_awaited(&self, id: u8) -> bool {
        self.keys.iter().any(|key| {
            matches!(&key.state, KeyState::Undecided { modifiers, .. } if modifiers.contains(&id))
        })
    }

    /// The `up` of every withheld modifier no undecided key needs any more.
    fn release_modifiers(&mut self, actions: &mut Vec<Action>) {
        let free: Vec<u8> = self
            .keys
            .iter()
            .filter(|key| matches!(key.state, KeyState::Withheld) && !self.is_awaited(key.id))
            .map(|key| key.id)
            .collect();
        self.keys.retain(|key| !free.contains(&key.id));
        actions.extend(free.into_iter().map(|id| event(id, Press::Short, false)));
    }
}

fn event(id: u8, press: Press, down: bool) -> Action {
    Action::Send(ServerMessage::Key {
        key: key_name(id),
        id,
        press,
        down,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: u64 = 500;

    /// A core and its clock: every step names its time in milliseconds.
    struct Rig {
        core: Core,
        start: Instant,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                core: Core::new(Duration::from_millis(LONG)),
                start: Instant::now(),
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.start + Duration::from_millis(ms)
        }

        /// The device reports `ids` as the keys down.
        fn keys(&mut self, ms: u64, ids: &[u8]) -> Vec<Action> {
            let now = self.at(ms);
            self.core.on_report(&keys(ids), now)
        }

        fn tick(&mut self, ms: u64) -> Vec<Action> {
            let now = self.at(ms);
            self.core.tick(now)
        }

        fn deadline(&self) -> Option<u64> {
            let at = self.core.next_deadline()?;
            Some(at.duration_since(self.start).as_millis() as u64)
        }
    }

    fn keys(ids: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0_u8; 13];
        bytes[0] = 0x1c;
        bytes[1..=ids.len()].copy_from_slice(ids);
        bytes
    }

    fn key(name: &str, id: u8, press: Press, down: bool) -> Action {
        Action::Send(ServerMessage::Key {
            key: name.into(),
            id,
            press,
            down,
        })
    }

    #[test]
    fn a_short_press_is_down_at_release_then_up() {
        let mut rig = Rig::new();
        assert_eq!(rig.deadline(), None);
        assert!(rig.keys(0, &[3]).is_empty(), "not decided yet");
        assert_eq!(rig.deadline(), Some(LONG));
        assert!(rig.keys(100, &[3]).is_empty(), "a repeat is no new press");
        assert!(rig.tick(LONG - 1).is_empty());
        assert_eq!(
            rig.keys(LONG - 1, &[]),
            vec![key("t", 3, Press::Short, true)]
        );
        assert_eq!(rig.deadline(), Some(LONG + 99));
        assert!(rig.tick(LONG + 98).is_empty());
        assert_eq!(rig.tick(LONG + 99), vec![key("t", 3, Press::Short, false)]);
        assert_eq!(rig.deadline(), None);
    }

    #[test]
    fn a_long_press_is_down_while_held_then_up_at_release() {
        let mut rig = Rig::new();
        rig.keys(0, &[103]);
        assert_eq!(rig.tick(LONG), vec![key("v1", 103, Press::Long, true)]);
        assert_eq!(rig.deadline(), None);
        assert!(rig.tick(5000).is_empty(), "once only");
        assert_eq!(
            rig.keys(5001, &[]),
            vec![key("v1", 103, Press::Long, false)]
        );
    }

    #[test]
    fn a_release_read_after_the_threshold_ends_a_long_press() {
        let mut rig = Rig::new();
        rig.keys(0, &[13]);
        assert_eq!(
            rig.keys(LONG, &[]),
            vec![
                key("1", 13, Press::Long, true),
                key("1", 13, Press::Long, false)
            ]
        );
    }

    #[test]
    fn only_the_keys_3dxware_gives_a_long_press_have_one() {
        let timed = [
            "t", "r", "f", "roll", "iso", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11",
            "12", "v1", "v2", "v3",
        ];
        for (id, name) in smed_client::KEYS {
            let mut rig = Rig::new();
            let down = rig.keys(0, &[id]);
            if timed.contains(&name) {
                assert!(down.is_empty(), "{name}");
                assert_eq!(rig.tick(LONG), vec![key(name, id, Press::Long, true)]);
            } else {
                assert_eq!(down[0], key(name, id, Press::Short, true));
                assert!(rig.tick(5000).is_empty(), "{name}");
                assert_eq!(
                    rig.keys(5000, &[]),
                    vec![key(name, id, Press::Short, false)]
                );
            }
        }
    }

    #[test]
    fn a_second_press_within_the_first_ones_up_time_ends_the_first() {
        let mut rig = Rig::new();
        rig.keys(0, &[13]);
        rig.keys(50, &[]);
        assert_eq!(
            rig.keys(100, &[13]),
            vec![key("1", 13, Press::Short, false)]
        );
        assert_eq!(rig.keys(130, &[]), vec![key("1", 13, Press::Short, true)]);
        assert_eq!(rig.tick(230), vec![key("1", 13, Press::Short, false)]);
    }

    #[test]
    fn each_key_counts_for_itself() {
        // 1 held long, 7 touched meanwhile.
        let mut rig = Rig::new();
        rig.keys(0, &[13]);
        rig.keys(100, &[13, 19]);
        assert_eq!(rig.keys(200, &[13]), vec![key("7", 19, Press::Short, true)]);
        // Both are due by now, in the order of their times.
        assert_eq!(
            rig.tick(LONG),
            vec![
                key("7", 19, Press::Short, false),
                key("1", 13, Press::Long, true)
            ]
        );
        assert_eq!(rig.keys(900, &[]), vec![key("1", 13, Press::Long, false)]);
    }

    #[test]
    fn shift_released_first_goes_up_after_the_key_pressed_with_it() {
        let mut rig = Rig::new();
        assert_eq!(
            rig.keys(0, &[25]),
            vec![key("shift", 25, Press::Short, true)]
        );
        rig.keys(50, &[13, 25]);
        assert!(rig.keys(100, &[13]).is_empty(), "1 is not decided");
        assert_eq!(
            rig.keys(120, &[]),
            vec![
                key("1", 13, Press::Short, true),
                key("shift", 25, Press::Short, false)
            ]
        );
        assert_eq!(rig.tick(220), vec![key("1", 13, Press::Short, false)]);
    }

    #[test]
    fn a_withheld_modifier_goes_up_when_the_key_turns_long() {
        for id in [24, 25, 26] {
            let mut rig = Rig::new();
            rig.keys(0, &[id]);
            rig.keys(50, &[13, id]);
            rig.keys(100, &[13]);
            assert_eq!(rig.deadline(), Some(50 + LONG));
            assert_eq!(
                rig.tick(50 + LONG),
                vec![
                    key("1", 13, Press::Long, true),
                    key(&key_name(id), id, Press::Short, false)
                ]
            );
        }
    }

    #[test]
    fn a_modifier_waits_for_every_key_pressed_with_it_and_no_other() {
        let mut rig = Rig::new();
        rig.keys(0, &[25]);
        rig.keys(10, &[25, 13]);
        rig.keys(20, &[25, 13, 14]);
        // Shift and 1 go; 2 is still undecided. 3 is pressed after Shift went.
        assert_eq!(rig.keys(30, &[14]), vec![key("1", 13, Press::Short, true)]);
        rig.keys(40, &[14, 15]);
        assert_eq!(
            rig.keys(50, &[15]),
            vec![
                key("2", 14, Press::Short, true),
                key("shift", 25, Press::Short, false)
            ]
        );
        // A modifier pressed after the key does not wait for it.
        rig.keys(60, &[15, 26]);
        assert_eq!(
            rig.keys(70, &[15]),
            vec![key("ctrl", 26, Press::Short, false)]
        );
    }

    #[test]
    fn a_withheld_modifier_pressed_again_is_a_new_press() {
        let mut rig = Rig::new();
        rig.keys(0, &[25]);
        rig.keys(10, &[13, 25]);
        rig.keys(20, &[13]);
        assert_eq!(
            rig.keys(30, &[13, 25]),
            vec![
                key("shift", 25, Press::Short, false),
                key("shift", 25, Press::Short, true)
            ]
        );
        assert!(rig.keys(40, &[13]).is_empty(), "1 still needs Shift");
        assert_eq!(
            rig.keys(50, &[]),
            vec![
                key("1", 13, Press::Short, true),
                key("shift", 25, Press::Short, false)
            ]
        );
    }

    #[test]
    fn shift_and_a_key_in_one_report_belong_together() {
        let mut rig = Rig::new();
        assert_eq!(
            rig.keys(0, &[13, 25]),
            vec![key("shift", 25, Press::Short, true)]
        );
        assert!(rig.keys(50, &[13]).is_empty(), "Shift waits for 1");
        assert_eq!(rig.keys(60, &[]).len(), 2);
    }

    #[test]
    fn several_keys_change_at_once_ups_first() {
        let mut rig = Rig::new();
        rig.keys(0, &[25, 1]);
        assert_eq!(
            rig.keys(10, &[25, 176]),
            vec![
                key("menu", 1, Press::Short, false),
                key("space", 176, Press::Short, true)
            ]
        );
    }

    #[test]
    fn the_lock_key_toggles_lock_led_and_rotation() {
        let mut rig = Rig::new();
        let motion = [0x01, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0, 6, 0];
        let now = rig.at(0);
        assert_eq!(rig.core.led_report(), vec![0x04, 0x01]);
        assert_eq!(
            rig.keys(0, &[27]),
            vec![
                key("lock", 27, Press::Short, true),
                Action::Output(vec![0x04, 0x03]),
                Action::Send(ServerMessage::Lock { on: true }),
            ]
        );
        assert_eq!(
            rig.core.on_report(&motion, now),
            vec![Action::Send(ServerMessage::Motion {
                t: [1, 2, 3],
                r: [0, 0, 0]
            })]
        );
        rig.keys(10, &[]);
        let actions = rig.keys(20, &[27]);
        assert_eq!(actions[1], Action::Output(vec![0x04, 0x01]));
        assert!(!rig.core.lock());
        assert_eq!(
            rig.core.on_report(&motion, now),
            vec![Action::Send(ServerMessage::Motion {
                t: [1, 2, 3],
                r: [4, 5, 6]
            })]
        );
    }

    #[test]
    fn a_motion_report_brings_what_is_due() {
        let mut rig = Rig::new();
        rig.keys(0, &[13]);
        let now = rig.at(LONG);
        let actions = rig.core.on_report(&[0x01; 13], now);
        assert_eq!(actions[0], key("1", 13, Press::Long, true));
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn set_lock_only_acts_on_a_change() {
        let mut core = Core::default();
        assert!(core.set_lock(false).is_empty());
        assert_eq!(core.set_lock(true).len(), 2);
        assert!(core.set_lock(true).is_empty());
    }

    #[test]
    fn keys_down_go_up_when_the_device_goes_and_an_undecided_one_is_dropped() {
        let mut rig = Rig::new();
        rig.keys(0, &[14]);
        rig.tick(LONG); // 2: long
        rig.keys(600, &[14, 1]); // Menu: down
        rig.keys(610, &[14, 1, 15]);
        rig.keys(620, &[14, 1]); // 3: tapped
        rig.keys(630, &[14, 1, 25]);
        rig.keys(640, &[14, 1, 25, 13]);
        rig.keys(650, &[14, 1, 13]); // Shift: withheld, 1: undecided
        rig.core.set_lock(true);
        assert_eq!(
            rig.core.device_gone(),
            vec![
                key("2", 14, Press::Long, false),
                key("menu", 1, Press::Short, false),
                key("3", 15, Press::Short, false),
                key("shift", 25, Press::Short, false),
            ]
        );
        assert_eq!(rig.deadline(), None);
        assert!(rig.core.lock(), "the lock survives a re-plug");
        assert!(rig.keys(700, &[]).is_empty(), "nothing is left over");
    }

    /// A press as made on the device, and what clients were told of it.
    struct Made {
        id: u8,
        since: u64,
        until: u64,
        modifiers: Vec<u8>,
        seen: Option<Press>,
    }

    #[test]
    fn random_presses_all_arrive_once_and_none_stays_down() {
        const POOL: [u8; 8] = [13, 14, 3, 103, 24, 25, 26, 1];
        const STEPS: usize = 40;
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for round in 0..2000 {
            let mut rig = Rig::new();
            let mut held: Vec<u8> = Vec::new();
            let mut made: Vec<Made> = Vec::new();
            let mut down: Vec<(u8, Press)> = Vec::new();
            let mut now = 0;
            for step in 0..=STEPS {
                now += random(300);
                let id = POOL[random(POOL.len() as u64) as usize];
                let before = held.clone();
                if step == STEPS {
                    held.clear();
                } else if held.contains(&id) {
                    held.retain(|&other| other != id);
                } else {
                    let modifiers = held.iter().copied();
                    made.push(Made {
                        id,
                        since: now,
                        until: 0,
                        modifiers: modifiers.filter(|id| MODIFIER_KEYS.contains(id)).collect(),
                        seen: None,
                    });
                    held.push(id);
                }
                for id in before.iter().filter(|id| !held.contains(id)) {
                    made.iter_mut().rfind(|m| m.id == *id).unwrap().until = now;
                }
                let mut actions = rig.keys(now, &held);
                if step == STEPS {
                    actions.extend(rig.tick(now + 100));
                }
                for action in actions {
                    let Action::Send(ServerMessage::Key {
                        id,
                        press,
                        down: goes_down,
                        ..
                    }) = action
                    else {
                        panic!("round {round}: {action:?}");
                    };
                    let at = down.iter().position(|&(other, _)| other == id);
                    if !goes_down {
                        let at = at.unwrap_or_else(|| panic!("round {round}: {id} up only"));
                        assert_eq!(down.remove(at), (id, press), "round {round}");
                        continue;
                    }
                    assert_eq!(at, None, "round {round}: {id} down twice");
                    down.push((id, press));
                    let press_made = made.iter_mut().find(|m| m.id == id && m.seen.is_none());
                    let press_made = press_made.unwrap();
                    press_made.seen = Some(press);
                    for modifier in &press_made.modifiers {
                        assert!(
                            down.iter().any(|(id, _)| id == modifier),
                            "round {round}: {id} without {modifier}"
                        );
                    }
                }
            }
            assert_eq!(down, vec![], "round {round}: left down");
            assert_eq!(rig.deadline(), None, "round {round}");
            for m in &made {
                let long = TIMED_KEYS.contains(&m.id) && m.until - m.since >= LONG;
                let press = if long { Press::Long } else { Press::Short };
                assert_eq!(
                    m.seen,
                    Some(press),
                    "round {round}: {} at {}",
                    m.id,
                    m.since
                );
            }
        }
    }
}
