//! Layered keymaps for the keyboard's stand-in pad (`MACBOX_KEYMAP=<file>`).
//!
//! A keymap is a TOML file of named layers. Each layer binds keys, mouse
//! buttons and the wheel to pad buttons, triggers and stick directions; one
//! layer is active at a time. Bindings may tap a button instead of holding
//! it, tap and then hold it, or repeat taps while the key is held. Keys
//! switch layers: on press, or on a short press and release (a key that
//! presses a button can also flip the layer). `docs/keymaps/example.toml`
//! documents the format.
//!
//! A tap reaches the title through the latch (`MACBOX_INPUT_LATCH`), so a
//! title that reads its pad less often than we poll still sees it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

/// Mouse buttons and wheel notches as [`super::MouseState::buttons`] bits.
pub(super) const MOUSE_LEFT: u32 = 0x1;
pub(super) const MOUSE_RIGHT: u32 = 0x2;
pub(super) const MOUSE_MIDDLE: u32 = 0x4;
pub(super) const MOUSE_X1: u32 = 0x8;
pub(super) const MOUSE_X2: u32 = 0x10;
pub(super) const WHEEL_UP: u32 = 0x20;
pub(super) const WHEEL_DOWN: u32 = 0x40;

/// An input: a virtual key below 0x100, a mouse bit index from 0x100 on.
type Input = u16;
const MOUSE_INPUT: Input = 0x100;

/// Tap length when the keymap names none (`tap_ms`): long enough that a title
/// running at 15 fps without the latch still sees it.
const DEFAULT_TAP_MS: u64 = 80;
/// The gap a tap needs before the next press: two polls.
const MIN_GAP_US: u64 = 16_000;

/// The active layer's name for the FPS HUD, up to 8 ASCII bytes packed
/// little-endian; 0 without a layered keymap.
static HUD_TAG: AtomicU64 = AtomicU64::new(0);

/// What the HUD shows for the active layer (see [`HUD_TAG`]).
#[cfg(windows)]
pub(super) fn hud_tag() -> u64 {
    HUD_TAG.load(Ordering::Relaxed)
}

fn pack_tag(name: &str) -> u64 {
    name.bytes()
        .take(8)
        .enumerate()
        .fold(0, |tag, (i, b)| tag | u64::from(b) << (8 * i))
}

/// Which stand-in layout `MACBOX_KEYMAP` asks for.
#[derive(Clone, Debug)]
pub(super) enum Choice {
    /// Unset or `legacy`: the original table.
    Legacy,
    /// `pc`: the flat PC table.
    Pc,
    /// A keymap file: layers.
    Layers(Keymap),
}

impl Choice {
    pub(super) fn from_env() -> Choice {
        let value = std::env::var("MACBOX_KEYMAP").ok();
        let choice = Choice::from_value(value.as_deref(), |path| std::fs::read_to_string(path));
        match &choice {
            Choice::Layers(map) => tracing::info!(
                keymap = value.as_deref().unwrap_or_default(),
                layers = %map.names().join(","),
                "keyboard keymap with layers (MACBOX_KEYMAP)"
            ),
            Choice::Pc | Choice::Legacy => {}
        }
        choice
    }

    /// `value` as `MACBOX_KEYMAP` has it; `read` reads a keymap file. A file
    /// that does not load is logged and the `pc` table takes its place.
    fn from_value(value: Option<&str>, read: impl Fn(&str) -> std::io::Result<String>) -> Choice {
        let value = value.map(str::trim).unwrap_or_default();
        if value.is_empty() || value.eq_ignore_ascii_case("legacy") {
            return Choice::Legacy;
        }
        if value.eq_ignore_ascii_case("pc") {
            return Choice::Pc;
        }
        let loaded = read(value)
            .map_err(|e| format!("cannot read it: {e}"))
            .and_then(|text| Keymap::parse(&text));
        match loaded {
            Ok(map) => Choice::Layers(map),
            Err(error) => {
                tracing::warn!(
                    keymap = value,
                    %error,
                    "MACBOX_KEYMAP: keymap not loaded; using the pc layout"
                );
                Choice::Pc
            }
        }
    }
}

/// What a binding drives.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Target {
    Button(u32),
    /// Left (`false`) or right trigger, to the binding's value.
    Trigger(bool),
    /// Stick axis (left x, left y, right x, right y) toward `sign`.
    Axis(usize, f32),
    /// Scales the left (`false`) or right stick's key-driven deflection.
    Scale(bool),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// Down while the key is down.
    Hold,
    /// Down for `tap` from the press.
    Tap,
    /// A tap, then down again from `delay` after the press while the key
    /// stays down.
    TapThenHold,
    /// A tap every `every` while the key is down.
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Switch {
    /// Between the keymap's `toggle` pair.
    Toggle,
    To(usize),
}

#[derive(Clone, Debug)]
struct Binding {
    input: Input,
    targets: Vec<Target>,
    value: f32,
    mode: Mode,
    tap: u64,
    delay: u64,
    every: u64,
    switch: Option<Switch>,
    /// Switches when released (within `max`, 0 for any hold) rather than
    /// when pressed.
    on_release: bool,
    max: u64,
}

#[derive(Clone, Debug)]
struct Layer {
    name: String,
    bindings: Vec<Binding>,
    mouse_look: bool,
    steer_ramp: bool,
}

/// A parsed keymap file.
#[derive(Clone, Debug)]
pub(super) struct Keymap {
    layers: Vec<Layer>,
    start: usize,
    toggle: (usize, usize),
}

/// The pad buttons by name.
fn button(name: &str) -> Option<u32> {
    Some(match name.to_ascii_lowercase().as_str() {
        "a" => A,
        "b" => B,
        "x" => X,
        "y" => Y,
        "lb" => LEFT_SHOULDER,
        "rb" => RIGHT_SHOULDER,
        "ls" | "l3" => LEFT_STICK,
        "rs" | "r3" => RIGHT_STICK,
        "view" | "back" => VIEW,
        "menu" | "start" => MENU,
        "dup" => UP,
        "ddown" => DOWN,
        "dleft" => LEFT,
        "dright" => RIGHT,
        _ => return None,
    })
}

fn target(name: &str) -> Option<Target> {
    if let Some(bit) = button(name) {
        return Some(Target::Button(bit));
    }
    Some(match name.to_ascii_lowercase().as_str() {
        "lt" => Target::Trigger(false),
        "rt" => Target::Trigger(true),
        "lx+" => Target::Axis(0, 1.0),
        "lx-" => Target::Axis(0, -1.0),
        "ly+" => Target::Axis(1, 1.0),
        "ly-" => Target::Axis(1, -1.0),
        "rx+" => Target::Axis(2, 1.0),
        "rx-" => Target::Axis(2, -1.0),
        "ry+" => Target::Axis(3, 1.0),
        "ry-" => Target::Axis(3, -1.0),
        "lscale" => Target::Scale(false),
        "rscale" => Target::Scale(true),
        _ => return None,
    })
}

/// A key or mouse input by name: letters, digits, `F1`-`F24`, named keys,
/// mouse buttons, the wheel, or a virtual key as `0x..`.
fn input(name: &str) -> Option<Input> {
    let lower = name.trim().to_ascii_lowercase();
    let b = lower.as_bytes();
    if b.len() == 1 && b[0].is_ascii_alphanumeric() {
        return Some(Input::from(b[0].to_ascii_uppercase()));
    }
    if let Some(hex) = lower.strip_prefix("0x") {
        return u8::from_str_radix(hex, 16)
            .ok()
            .filter(|vk| *vk != 0)
            .map(Input::from);
    }
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        return (1..=24).contains(&n).then(|| 0x6F + Input::from(n));
    }
    if let Some(n) = lower.strip_prefix("num").and_then(|n| n.parse::<u8>().ok()) {
        return (n <= 9).then(|| 0x60 + Input::from(n));
    }
    let mouse = |bit: u32| MOUSE_INPUT + bit.trailing_zeros() as Input;
    Some(match lower.as_str() {
        "backspace" | "back" => 0x08,
        "tab" => 0x09,
        "enter" | "return" => 0x0D,
        "pause" => 0x13,
        "capslock" => 0x14,
        "esc" | "escape" => 0x1B,
        "space" => 0x20,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "insert" => 0x2D,
        "delete" => 0x2E,
        "lcmd" | "lwin" => 0x5B,
        "rcmd" | "rwin" => 0x5C,
        "nummul" => 0x6A,
        "numadd" => 0x6B,
        "numsub" => 0x6D,
        "numdot" => 0x6E,
        "numdiv" => 0x6F,
        "lshift" => 0xA0,
        "rshift" => 0xA1,
        "lctrl" => 0xA2,
        "rctrl" => 0xA3,
        "lalt" | "loption" => 0xA4,
        "ralt" | "roption" => 0xA5,
        "semicolon" => 0xBA,
        "equals" => 0xBB,
        "comma" => 0xBC,
        "minus" => 0xBD,
        "period" => 0xBE,
        "slash" => 0xBF,
        "backquote" => 0xC0,
        "lbracket" => 0xDB,
        "backslash" => 0xDC,
        "rbracket" => 0xDD,
        "quote" => 0xDE,
        "lmb" | "mouse1" => mouse(MOUSE_LEFT),
        "rmb" | "mouse2" => mouse(MOUSE_RIGHT),
        "mmb" | "mouse3" => mouse(MOUSE_MIDDLE),
        "mouse4" | "x1" => mouse(MOUSE_X1),
        "mouse5" | "x2" => mouse(MOUSE_X2),
        "wheelup" => mouse(WHEEL_UP),
        "wheeldown" => mouse(WHEEL_DOWN),
        _ => return None,
    })
}

fn ms(value: &toml::Value, what: &str) -> Result<u64, String> {
    value
        .as_integer()
        .and_then(|v| u64::try_from(v).ok())
        .filter(|v| *v <= 60_000)
        .map(|v| v * 1000)
        .ok_or_else(|| format!("{what} wants milliseconds from 0 to 60000"))
}

fn targets(value: &toml::Value, key: &str) -> Result<Vec<Target>, String> {
    let names: Vec<&str> = match value {
        toml::Value::String(s) => vec![s],
        toml::Value::Array(list) => list
            .iter()
            .map(|v| {
                v.as_str()
                    .ok_or_else(|| format!("{key}: targets are names"))
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(format!("{key}: a target name, a list of them, or a table")),
    };
    names
        .into_iter()
        .filter(|n| !n.eq_ignore_ascii_case("none"))
        .map(|n| target(n).ok_or_else(|| format!("{key}: unknown target `{n}`")))
        .collect()
}

impl Keymap {
    /// Parses a keymap file; the error names what is wrong. Without `start`
    /// the first layer in the file is active at first; without `toggle` a
    /// toggle flips between the first two layers.
    pub(super) fn parse(text: &str) -> Result<Keymap, String> {
        let root: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        let mut tap_ms = DEFAULT_TAP_MS * 1000;
        let (mut start, mut toggle, mut common, mut layers) = (None, None, None, None);
        for (key, value) in &root {
            match key.as_str() {
                "tap_ms" => tap_ms = ms(value, "tap_ms")?.max(MIN_GAP_US),
                "start" => start = Some(value.as_str().ok_or("start wants a layer name")?),
                "toggle" => toggle = Some(value.as_array().ok_or("toggle wants two layer names")?),
                "common" => common = Some(value.as_table().ok_or("[common] is a table")?),
                "layers" => layers = Some(value.as_table().ok_or("[layers] is a table")?),
                other => return Err(format!("unknown setting `{other}`")),
            }
        }
        let layers = layers
            .filter(|l| !l.is_empty())
            .ok_or("no [layers.<name>] tables")?;
        let names: Vec<&String> = layers.keys().collect();
        for name in &names {
            let ok = name.len() <= 16
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !ok {
                return Err(format!(
                    "layer name `{name}`: up to 16 letters, digits, `_`, `-`"
                ));
            }
        }
        let find = |name: &str| {
            names
                .iter()
                .position(|n| n.as_str() == name)
                .ok_or_else(|| format!("no layer `{name}`"))
        };
        let start = match start {
            Some(name) => find(name)?,
            None => 0,
        };
        let toggle = match toggle {
            Some(pair) => match pair.as_slice() {
                [a, b] => (
                    find(a.as_str().ok_or("toggle wants two layer names")?)?,
                    find(b.as_str().ok_or("toggle wants two layer names")?)?,
                ),
                _ => return Err("toggle wants two layer names".into()),
            },
            None => (0, usize::from(names.len() > 1)),
        };
        let common = match common {
            Some(table) => Self::bindings(table, "common", tap_ms, &find)?,
            None => Vec::new(),
        };
        let mut parsed = Vec::new();
        for (name, value) in layers {
            let table = value
                .as_table()
                .ok_or_else(|| format!("[layers.{name}] is a table"))?;
            let mut layer = Layer {
                name: name.clone(),
                bindings: Vec::new(),
                mouse_look: true,
                steer_ramp: false,
            };
            for (key, value) in table {
                let flag = || {
                    value
                        .as_bool()
                        .ok_or_else(|| format!("{name}.{key} wants true or false"))
                };
                match key.as_str() {
                    "mouse_look" => layer.mouse_look = flag()?,
                    "steer_ramp" => layer.steer_ramp = flag()?,
                    "bind" => {
                        let bind = value
                            .as_table()
                            .ok_or_else(|| format!("[layers.{name}.bind] is a table"))?;
                        layer.bindings = Self::bindings(bind, name, tap_ms, &find)?;
                    }
                    other => return Err(format!("layers.{name}: unknown setting `{other}`")),
                }
            }
            for c in &common {
                if !layer.bindings.iter().any(|b| b.input == c.input) {
                    layer.bindings.push(c.clone());
                }
            }
            parsed.push(layer);
        }
        Ok(Keymap {
            layers: parsed,
            start,
            toggle,
        })
    }

    fn bindings(
        table: &toml::Table,
        section: &str,
        tap: u64,
        find: &dyn Fn(&str) -> Result<usize, String>,
    ) -> Result<Vec<Binding>, String> {
        table
            .iter()
            .map(|(key, value)| {
                let at = format!("{section}.{key}");
                let input = input(key).ok_or_else(|| format!("{at}: unknown key `{key}`"))?;
                let wheel = input >= MOUSE_INPUT
                    && (u32::from(1u16 << (input - MOUSE_INPUT)) & (WHEEL_UP | WHEEL_DOWN)) != 0;
                Self::binding(input, value, &at, tap, wheel, find)
            })
            .collect()
    }

    fn binding(
        input: Input,
        value: &toml::Value,
        at: &str,
        tap: u64,
        wheel: bool,
        find: &dyn Fn(&str) -> Result<usize, String>,
    ) -> Result<Binding, String> {
        let mut b = Binding {
            input,
            targets: Vec::new(),
            value: 1.0,
            mode: Mode::Hold,
            tap,
            delay: 250_000,
            every: 150_000,
            switch: None,
            on_release: false,
            max: 1_000_000,
        };
        let Some(table) = value.as_table() else {
            b.targets = targets(value, at)?;
            return Ok(b);
        };
        let mut when = None;
        for (key, v) in table {
            match key.as_str() {
                "to" => b.targets = targets(v, at)?,
                "value" => {
                    let f = v
                        .as_float()
                        .or_else(|| v.as_integer().map(|i| i as f64))
                        .filter(|f| (0.0..=1.0).contains(f))
                        .ok_or_else(|| format!("{at}.value wants 0 to 1"))?;
                    b.value = f as f32;
                }
                "mode" => {
                    b.mode = match v.as_str().unwrap_or_default() {
                        "hold" => Mode::Hold,
                        "tap" => Mode::Tap,
                        "tap_then_hold" => Mode::TapThenHold,
                        "repeat" => Mode::Repeat,
                        _ => {
                            return Err(format!("{at}.mode: hold, tap, tap_then_hold or repeat"));
                        }
                    }
                }
                "tap_ms" => b.tap = ms(v, &format!("{at}.tap_ms"))?.max(MIN_GAP_US),
                "delay_ms" => b.delay = ms(v, &format!("{at}.delay_ms"))?,
                "every_ms" => b.every = ms(v, &format!("{at}.every_ms"))?,
                "max_ms" => b.max = ms(v, &format!("{at}.max_ms"))?,
                "layer" => {
                    let name = v
                        .as_str()
                        .ok_or_else(|| format!("{at}.layer wants a name"))?;
                    b.switch = Some(if name == "toggle" {
                        Switch::Toggle
                    } else {
                        Switch::To(find(name).map_err(|e| format!("{at}.layer: {e}"))?)
                    });
                }
                "when" => {
                    when = Some(match v.as_str().unwrap_or_default() {
                        "press" => false,
                        "release" => true,
                        _ => return Err(format!("{at}.when: press or release")),
                    })
                }
                other => return Err(format!("{at}: unknown setting `{other}`")),
            }
        }
        if wheel && b.mode != Mode::Hold {
            return Err(format!("{at}: the wheel only holds (one notch, one press)"));
        }
        // A key that also presses something switches after its release; a
        // key that only switches does so at once.
        b.on_release = when.unwrap_or(!b.targets.is_empty());
        if b.switch.is_none() && when.is_some() {
            return Err(format!("{at}.when needs a layer"));
        }
        match b.mode {
            Mode::TapThenHold if b.delay < b.tap + MIN_GAP_US => Err(format!(
                "{at}: delay_ms must leave {} ms after the tap",
                MIN_GAP_US / 1000
            )),
            Mode::Repeat if b.every < b.tap + MIN_GAP_US => Err(format!(
                "{at}: every_ms must leave {} ms after each tap",
                MIN_GAP_US / 1000
            )),
            _ => Ok(b),
        }
    }

    fn names(&self) -> Vec<&str> {
        self.layers.iter().map(|l| l.name.as_str()).collect()
    }
}

/// The stand-in pad from keys and mouse buttons under a keymap, and whether
/// the active layer takes mouse look and eases in the keys' left-stick X.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Output {
    pub(super) pad: PadState,
    pub(super) mouse_look: bool,
    pub(super) steer_ramp: bool,
}

/// A keymap in use: the active layer, inputs down at the last poll, and
/// when each binding of the active layer was last pressed.
pub(super) struct Mapper {
    map: Keymap,
    active: usize,
    down: Vec<Input>,
    pressed: HashMap<usize, u64>,
}

impl Mapper {
    pub(super) fn new(map: Keymap) -> Mapper {
        let active = map.start;
        HUD_TAG.store(pack_tag(&map.layers[active].name), Ordering::Relaxed);
        Mapper {
            map,
            active,
            down: Vec::new(),
            pressed: HashMap::new(),
        }
    }

    /// The active layer's name.
    pub(super) fn layer(&self) -> &str {
        &self.map.layers[self.active].name
    }

    fn switch_to(&mut self, to: usize) {
        if to == self.active {
            return;
        }
        self.active = to;
        self.pressed.clear();
        HUD_TAG.store(pack_tag(self.layer()), Ordering::Relaxed);
        tracing::info!(layer = self.layer(), "keymap layer");
    }

    /// One poll: `keys` held (virtual keys), mouse `buttons`, at `now` (µs).
    pub(super) fn step(&mut self, keys: &[u8], buttons: u32, now: u64) -> Output {
        let mut down: Vec<Input> = keys.iter().map(|&vk| Input::from(vk)).collect();
        down.extend(
            (0..7)
                .filter(|i| buttons & (1 << i) != 0)
                .map(|i| MOUSE_INPUT + i),
        );
        let was = std::mem::replace(&mut self.down, down);
        let is_down = |input: Input, list: &[Input]| list.contains(&input);

        // Layer switches first: the poll that switches drives the new layer.
        let mut switched_by = None;
        for (i, b) in self.map.layers[self.active].bindings.iter().enumerate() {
            let Some(switch) = b.switch else { continue };
            let (now_down, was_down) = (is_down(b.input, &self.down), is_down(b.input, &was));
            let switch_now = if b.on_release {
                !now_down
                    && was_down
                    && self
                        .pressed
                        .get(&i)
                        .is_some_and(|&t| b.max == 0 || now.saturating_sub(t) <= b.max)
            } else {
                now_down && !was_down
            };
            if switch_now {
                let (a, z) = self.map.toggle;
                let to = match switch {
                    Switch::To(to) => to,
                    Switch::Toggle if self.active == a => z,
                    Switch::Toggle => a,
                };
                switched_by = Some((b.input, to));
                break;
            }
        }
        if let Some((_, to)) = switched_by {
            self.switch_to(to);
        }

        let layer = &self.map.layers[self.active];
        let mut pad = PadState::default();
        let mut axes = [0.0f32; 4];
        let mut scale = [1.0f32; 2];
        for (i, b) in layer.bindings.iter().enumerate() {
            let now_down = is_down(b.input, &self.down);
            if now_down && !is_down(b.input, &was) && switched_by.map(|s| s.0) != Some(b.input) {
                self.pressed.insert(i, now);
            }
            let since = self.pressed.get(&i).map(|&t| now.saturating_sub(t));
            let on = match b.mode {
                Mode::Hold => now_down,
                Mode::Tap => since.is_some_and(|s| s < b.tap),
                Mode::TapThenHold => since.is_some_and(|s| s < b.tap || (now_down && s >= b.delay)),
                Mode::Repeat => now_down && since.is_some_and(|s| s % b.every < b.tap),
            };
            if !on {
                continue;
            }
            for t in &b.targets {
                match *t {
                    Target::Button(bit) => pad.buttons |= bit,
                    Target::Trigger(false) => pad.left_trigger = pad.left_trigger.max(b.value),
                    Target::Trigger(true) => pad.right_trigger = pad.right_trigger.max(b.value),
                    Target::Axis(axis, sign) => axes[axis] += sign * b.value,
                    Target::Scale(right) => {
                        let s = &mut scale[usize::from(right)];
                        *s = s.min(b.value);
                    }
                }
            }
        }
        let axis = |i: usize| axes[i].clamp(-1.0, 1.0) * scale[i / 2];
        pad.left_x = axis(0);
        pad.left_y = axis(1);
        pad.right_x = axis(2);
        pad.right_y = axis(3);
        Output {
            pad,
            mouse_look: layer.mouse_look,
            steer_ramp: layer.steer_ramp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1000;

    fn mapper(text: &str) -> Mapper {
        Mapper::new(Keymap::parse(text).unwrap())
    }

    /// A synthetic two-layer keymap; `default` comes first in the file.
    const TWO_LAYERS: &str = r#"
tap_ms = 80

[common]
F = { to = "Y", layer = "toggle", max_ms = 1000 }
G = { layer = "toggle" }
F1 = { layer = "default" }
F2 = { layer = "alt" }
Esc = "Menu"

[layers.default.bind]
W = "LY+"
S = "LY-"
A = "LX-"
D = "LX+"
LAlt = { to = "LScale", value = 0.42 }
LShift = { to = "LS", mode = "tap_then_hold", delay_ms = 250 }
Space = "X"
Q = "RB"
Tab = "LB"
LMB = "RT"
RMB = "LT"
WheelUp = "LB"
WheelDown = "RB"

[layers.alt]
steer_ramp = true

[layers.alt.bind]
W = "RT"
S = "LT"
A = "LX-"
D = "LX+"
Space = "RB"
E = "LS"
H = "DRight"
RMB = "LB"
"#;

    fn two_layers() -> Mapper {
        mapper(TWO_LAYERS)
    }

    #[test]
    fn layers_keep_file_order_and_the_first_ones_are_the_defaults() {
        let map = Keymap::parse(TWO_LAYERS).unwrap();
        assert_eq!(map.names(), ["default", "alt"]);
        assert_eq!(map.start, 0);
        assert_eq!(map.toggle, (0, 1));
        assert!(map.layers[1].steer_ramp && !map.layers[0].steer_ramp);
        assert!(map.layers[0].mouse_look);

        let three = "[layers.zeta]\n[layers.alpha]\n[layers.mid]";
        let map = Keymap::parse(three).unwrap();
        assert_eq!(map.names(), ["zeta", "alpha", "mid"]);
        assert_eq!((map.start, map.toggle), (0, (0, 1)));
        let with = format!("start = \"mid\"\ntoggle = [\"mid\", \"zeta\"]\n{three}");
        let map = Keymap::parse(&with).unwrap();
        assert_eq!((map.start, map.toggle), (2, (2, 0)));
        let map = Keymap::parse("[layers.only]").unwrap();
        assert_eq!((map.start, map.toggle), (0, (0, 0)));
    }

    #[test]
    fn the_documented_example_parses() {
        let map = Keymap::parse(include_str!("../../../../docs/keymaps/example.toml")).unwrap();
        assert_eq!(map.names(), ["default", "alt"]);
        assert_eq!((map.start, map.toggle), (0, (0, 1)));
        assert!(!map.layers[1].mouse_look && map.layers[1].steer_ramp);
    }

    #[test]
    fn names_parse_and_mistakes_are_named() {
        assert_eq!(input("w"), Some(0x57));
        assert_eq!(input("7"), Some(0x37));
        assert_eq!(input("F1"), Some(0x70));
        assert_eq!(input("f24"), Some(0x87));
        assert_eq!(input("LAlt"), Some(0xA4));
        assert_eq!(input("num5"), Some(0x65));
        assert_eq!(input("0x41"), Some(0x41));
        assert_eq!(input("LMB"), Some(MOUSE_INPUT));
        assert_eq!(input("WheelDown"), Some(MOUSE_INPUT + 6));
        assert_eq!(input("F25"), None);
        assert_eq!(target("dleft"), Some(Target::Button(LEFT)));
        assert_eq!(target("RT"), Some(Target::Trigger(true)));
        assert_eq!(target("LY-"), Some(Target::Axis(1, -1.0)));

        let error = |text: &str| Keymap::parse(text).unwrap_err();
        assert!(error("").contains("no [layers"));
        assert!(error("[layers.a.bind]\nW = \"LZ+\"").contains("unknown target `LZ+`"));
        assert!(error("[layers.a.bind]\nHyper = \"A\"").contains("unknown key `Hyper`"));
        assert!(error("[layers.a.bind]\nG = { layer = \"b\" }").contains("no layer `b`"));
        assert!(error("[layers.a]\nmouse = true").contains("unknown setting `mouse`"));
        assert!(error("start = \"b\"\n[layers.a]").contains("no layer `b`"));
        assert!(
            error("[layers.a.bind]\nQ = { to = \"A\", mode = \"repeat\", every_ms = 90 }")
                .contains("every_ms")
        );
        assert!(
            error("[layers.a.bind]\nWheelUp = { to = \"A\", mode = \"tap\" }").contains("wheel")
        );
        assert!(error("[layers.a.bind]\nW = \"A\"\n[oops").len() > 3);
    }

    #[test]
    fn a_file_that_does_not_load_falls_back_to_pc_and_names_keep_working() {
        let read = |text: &'static str| move |_: &str| Ok(text.to_string());
        let missing = |_: &str| Err(std::io::Error::other("missing"));
        assert!(matches!(Choice::from_value(None, missing), Choice::Legacy));
        assert!(matches!(
            Choice::from_value(Some("legacy"), missing),
            Choice::Legacy
        ));
        assert!(matches!(
            Choice::from_value(Some(" PC "), missing),
            Choice::Pc
        ));
        assert!(matches!(
            Choice::from_value(Some("/x/keys.toml"), missing),
            Choice::Pc
        ));
        assert!(matches!(
            Choice::from_value(Some("/x/keys.toml"), read("[layers.a.bind]\nW = \"Nope\"")),
            Choice::Pc
        ));
        assert!(matches!(
            Choice::from_value(Some("/x/keys.toml"), read("[layers.a.bind]\nW = \"LY+\"")),
            Choice::Layers(_)
        ));
    }

    #[test]
    fn the_first_layer_moves_the_left_stick_and_binds_the_mouse() {
        let mut m = two_layers();
        let out = m.step(&[b'W', b'D', 0xA4], MOUSE_LEFT | MOUSE_RIGHT, 0);
        assert!(
            (out.pad.left_y - 0.42).abs() < 1e-6,
            "LAlt scales the stick: {:?}",
            out.pad
        );
        assert!((out.pad.left_x - 0.42).abs() < 1e-6);
        assert_eq!((out.pad.left_trigger, out.pad.right_trigger), (1.0, 1.0));
        assert!(out.mouse_look && !out.steer_ramp);
        let out = m.step(&[0x20, b'Q', 0x09], WHEEL_UP, 8 * MS);
        assert_eq!(out.pad.buttons, X | RIGHT_SHOULDER | LEFT_SHOULDER);
    }

    #[test]
    fn in_the_second_layer_w_and_s_are_the_triggers() {
        let mut m = two_layers();
        m.step(b"G", 0, 0);
        assert_eq!(m.layer(), "alt");
        let out = m.step(b"WA", 0, 8 * MS);
        assert_eq!(out.pad.right_trigger, 1.0);
        assert_eq!(out.pad.left_trigger, 0.0);
        assert_eq!((out.pad.left_x, out.pad.left_y), (-1.0, 0.0));
        assert!(out.steer_ramp);
        let out = m.step(&[b'S', 0x20, b'E', b'H'], MOUSE_RIGHT, 16 * MS);
        assert_eq!((out.pad.left_trigger, out.pad.right_trigger), (1.0, 0.0));
        assert_eq!(
            out.pad.buttons,
            RIGHT_SHOULDER | LEFT_STICK | RIGHT | LEFT_SHOULDER
        );
        // The left mouse button is not bound in the second layer.
        assert_eq!(m.step(&[], MOUSE_LEFT, 24 * MS).pad, PadState::default());
    }

    #[test]
    fn the_toggle_and_force_keys_switch_layers() {
        let mut m = two_layers();
        m.step(b"G", 0, 0);
        assert_eq!(m.layer(), "alt");
        // Held: no second switch.
        m.step(b"G", 0, 8 * MS);
        assert_eq!(m.layer(), "alt");
        m.step(&[], 0, 16 * MS);
        m.step(b"G", 0, 24 * MS);
        assert_eq!(m.layer(), "default");
        m.step(&[], 0, 32 * MS);
        m.step(&[0x71], 0, 40 * MS);
        assert_eq!(m.layer(), "alt", "F2 forces alt");
        m.step(&[], 0, 48 * MS);
        m.step(&[0x71], 0, 56 * MS);
        assert_eq!(m.layer(), "alt", "and stays");
        m.step(&[0x70], 0, 64 * MS);
        assert_eq!(m.layer(), "default", "F1 forces default");
        assert_eq!(pack_tag("default"), u64::from_le_bytes(*b"default\0"));
        assert_eq!(pack_tag("a_long_name"), u64::from_le_bytes(*b"a_long_n"));
    }

    #[test]
    fn a_short_press_of_a_button_key_switches_after_release_a_long_one_not() {
        let mut m = two_layers();
        let out = m.step(b"F", 0, 0);
        assert_eq!(out.pad.buttons, Y);
        assert_eq!(m.layer(), "default", "not while held");
        m.step(b"F", 0, 300 * MS);
        let out = m.step(&[], 0, 400 * MS);
        assert_eq!(m.layer(), "alt");
        assert_eq!(out.pad.buttons, 0);
        // Back out with the same key.
        m.step(b"F", 0, 500 * MS);
        m.step(&[], 0, 600 * MS);
        assert_eq!(m.layer(), "default");
        // Held past max_ms (1 s): a long press, no switch.
        m.step(b"F", 0, 700 * MS);
        m.step(b"F", 0, 1800 * MS);
        m.step(&[], 0, 1808 * MS);
        assert_eq!(m.layer(), "default");
    }

    #[test]
    fn tap_then_hold_taps_releases_and_holds_again() {
        let mut m = two_layers();
        let ls =
            |m: &mut Mapper, keys: &[u8], t: u64| m.step(keys, 0, t * MS).pad.buttons & LEFT_STICK;
        assert_eq!(ls(&mut m, &[0xA0], 0), LEFT_STICK, "tap");
        assert_eq!(ls(&mut m, &[0xA0], 72), LEFT_STICK);
        assert_eq!(ls(&mut m, &[0xA0], 80), 0, "released after tap_ms");
        assert_eq!(ls(&mut m, &[0xA0], 240), 0);
        assert_eq!(ls(&mut m, &[0xA0], 250), LEFT_STICK, "second press");
        assert_eq!(ls(&mut m, &[0xA0], 2000), LEFT_STICK, "held");
        assert_eq!(ls(&mut m, &[], 2008), 0);
        // Let go early: the tap still runs its length, no second press.
        assert_eq!(ls(&mut m, &[0xA0], 3000), LEFT_STICK);
        assert_eq!(ls(&mut m, &[], 3020), LEFT_STICK);
        assert_eq!(ls(&mut m, &[], 3080), 0);
        assert_eq!(ls(&mut m, &[], 3300), 0);
    }

    #[test]
    fn tap_and_repeat_modes() {
        let mut m = mapper(
            "tap_ms = 50\n[layers.a.bind]\n\
             T = { to = \"A\", mode = \"tap\" }\n\
             R = { to = \"B\", mode = \"repeat\", every_ms = 100 }\n\
             X = { to = \"RT\", value = 0.5 }",
        );
        let at = |m: &mut Mapper, keys: &[u8], t: u64| m.step(keys, 0, t * MS).pad;
        assert_eq!(at(&mut m, b"T", 0).buttons, A);
        assert_eq!(at(&mut m, b"T", 40).buttons, A);
        assert_eq!(at(&mut m, b"T", 50).buttons, 0, "held, but tapped once");
        assert_eq!(at(&mut m, &[], 60).buttons, 0);
        let presses: Vec<u32> = (0..30)
            .map(|i| at(&mut m, b"R", 1000 + i * 10).buttons)
            .collect();
        let edges = presses
            .windows(2)
            .filter(|w| w[0] == 0 && w[1] == B)
            .count();
        assert_eq!(presses[0], B);
        assert_eq!(edges, 2, "three taps in 300 ms: {presses:?}");
        assert_eq!(at(&mut m, b"X", 2000).right_trigger, 0.5);
    }

    #[test]
    fn a_layer_binding_hides_the_common_one_and_none_unbinds() {
        let mut m = mapper(
            "[common]\nV = \"View\"\nM = \"Menu\"\n\
             [layers.a.bind]\nV = \"A\"\n\
             [layers.b.bind]\nM = \"none\"\nG = { layer = \"a\" }",
        );
        assert_eq!(m.layer(), "a");
        assert_eq!(m.step(b"VM", 0, 0).pad.buttons, A | MENU);
        let mut m = mapper(
            "start = \"b\"\n[common]\nV = \"View\"\nM = \"Menu\"\n\
             [layers.a.bind]\nV = \"A\"\n[layers.b.bind]\nM = \"none\"",
        );
        assert_eq!(m.step(b"VM", 0, 0).pad.buttons, VIEW);
    }
}
