// Everything the dashboard asks of the system: Wi-Fi (iwd), sound (ALSA), Bluetooth (BlueZ), YARG
// updates, the song drive and power. Each command wrapper has a pure parser beside it that is
// unit tested on sample output; the wrappers themselves only run on the appliance.

use crate::model::*;
use crate::songcopy;
use std::io::{BufRead, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub const DATA: &str = "/data";
pub const ASOUND: &str = "/data/asound.conf";
/// The Bluetooth headset to play on whenever it is connected (its address); asound.conf only names it while it is.
pub const ASOUND_PREFER: &str = "/data/asound.prefer";
pub const CTL_SOCKET: &str = "/run/yargos-ctl.sock";

/// Run a command and return its combined output, or the output as an error if it failed.
pub fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    if out.status.success() { Ok(text) } else { Err(text.trim().to_string()) }
}

/// Like `run`, but gives up (and kills the command) after `secs`.
pub fn run_timeout(cmd: &str, args: &[&str], secs: u64) -> Result<String, String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{cmd}: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut text = String::new();
                if let Some(mut o) = child.stdout.take() {
                    let _ = o.read_to_string(&mut text);
                }
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_string(&mut text);
                }
                return if status.success() { Ok(text) } else { Err(text.trim().to_string()) };
            }
            Ok(None) if start.elapsed() > Duration::from_secs(secs) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

pub fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for n in chars.by_ref() {
                    if n.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

// ---- network ----------------------------------------------------------------------------------

/// `ip -4 -o addr show scope global` -> (interface, address) pairs.
pub fn parse_ip_addr(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let inet = f.iter().position(|&x| x == "inet")?;
            Some((f.get(1)?.trim_end_matches(':').to_string(), f.get(inet + 1)?.split('/').next()?.to_string()))
        })
        .collect()
}

pub fn wifi_device() -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir("/sys/class/net")
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("wireless").exists())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names.into_iter().next()
}

/// Did the owner switch Wi-Fi off (SYSTEM > Wi-Fi > Turn Wi-Fi off)? Kept in /data/yargos.conf as `WIFI=no`.
pub fn wifi_wanted_on() -> bool {
    std::fs::read_to_string(format!("{DATA}/yargos.conf")).map(|c| !c.lines().any(|l| l.trim() == "WIFI=no")).unwrap_or(true)
}

/// `iwctl device X show` -> is the adapter powered ("Powered   on")?
pub fn parse_powered(out: &str) -> Option<bool> {
    strip_ansi(out).lines().find_map(|l| {
        // (iwctl marks the settable properties with a leading "*")
        let mut w = l.split_whitespace().filter(|w| *w != "*");
        (w.next()? == "Powered").then(|| w.next().map(|v| v == "on"))?
    })
}

/// Is the Wi-Fi adapter on right now? (No adapter, or no answer: counts as on, there is nothing to show as off.)
pub fn wifi_powered() -> bool {
    let Some(d) = wifi_device() else { return true };
    run("iwctl", &["device", &d, "show"]).ok().and_then(|o| parse_powered(&o)).unwrap_or(true)
}

/// Switch the Wi-Fi adapter on or off, and remember it (it stays off after a restart: the dashboard applies it when it starts).
pub fn wifi_set_power(on: bool) -> Result<String, String> {
    let d = wifi_device().ok_or("No Wi-Fi adapter found")?;
    run_timeout("iwctl", &["device", &d, "set-property", "Powered", if on { "on" } else { "off" }], 15).map_err(|e| {
        let e = strip_ansi(&e);
        format!("Could not switch Wi-Fi {}: {}", if on { "on" } else { "off" }, e.lines().next().unwrap_or("").trim())
    })?;
    write_conf_flag("WIFI", on)?;
    Ok(format!("Wi-Fi is {}", if on { "on" } else { "off" }))
}

/// At start-up: if Wi-Fi was switched off before, keep it off (the network daemon powers the adapter on at boot).
pub fn wifi_apply_saved() {
    if !wifi_wanted_on() {
        if let Some(d) = wifi_device() {
            let _ = run_timeout("iwctl", &["device", &d, "set-property", "Powered", "off"], 15);
        }
    }
}

pub fn net_status() -> String {
    let addrs = run("ip", &["-4", "-o", "addr", "show", "scope", "global"]).map(|o| parse_ip_addr(&o)).unwrap_or_default();
    match addrs.first() {
        None if wifi_device().is_some() && !wifi_wanted_on() => "Wi-Fi is off".into(),
        None => "not connected".into(),
        Some((dev, ip)) if dev.starts_with("wl") => {
            let ssid = run("iwctl", &["station", dev, "show"])
                .ok()
                .and_then(|o| parse_connected_ssid(&o))
                .unwrap_or_default();
            if ssid.is_empty() { format!("Wi-Fi ({ip})") } else { format!("Wi-Fi: {ssid} ({ip})") }
        }
        Some((_, ip)) => format!("Wired ({ip})"),
    }
}

/// `iwctl station X show` -> the "Connected network" value.
pub fn parse_connected_ssid(out: &str) -> Option<String> {
    strip_ansi(out).lines().find_map(|l| {
        let t = l.trim();
        t.strip_prefix("Connected network").map(|r| r.trim().to_string())
    })
}

/// Rows of an iwctl table: skips headings and rules, returns (connected marker, columns).
fn table_rows(out: &str) -> Vec<(bool, Vec<String>)> {
    let mut rows = vec![];
    for line in strip_ansi(out).lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("---") {
            continue;
        }
        let marked = t.starts_with('>');
        let body = t.trim_start_matches('>').trim();
        let cols: Vec<String> = split_columns(body);
        rows.push((marked, cols));
    }
    // Drop the title line ("Available networks") and the header ("Network name ... Security ...").
    rows.into_iter()
        .filter(|(_, c)| {
            let first = c.first().map(String::as_str).unwrap_or("");
            !(first == "Available networks" || first == "Known Networks" || first == "Network name" || first == "Name")
        })
        .collect()
}

fn split_columns(s: &str) -> Vec<String> {
    let mut cols = vec![];
    let mut cur = String::new();
    let mut spaces = 0;
    for c in s.chars() {
        if c == ' ' {
            spaces += 1;
            cur.push(c);
        } else {
            if spaces >= 2 {
                cols.push(cur.trim().to_string());
                cur.clear();
            }
            spaces = 0;
            cur.push(c);
        }
    }
    if !cur.trim().is_empty() {
        cols.push(cur.trim().to_string());
    }
    cols
}

pub fn parse_networks(out: &str, known: &[String]) -> Vec<Network> {
    table_rows(out)
        .into_iter()
        .filter(|(_, c)| c.len() >= 2)
        .map(|(connected, c)| Network {
            known: known.contains(&c[0]),
            secured: c[1] != "open",
            signal: c.get(2).map(|s| s.chars().filter(|&x| x == '*').count().min(4) as u8).unwrap_or(0),
            connected,
            name: c[0].clone(),
        })
        .collect()
}

pub fn parse_known(out: &str) -> Vec<String> {
    table_rows(out).into_iter().filter_map(|(_, c)| c.into_iter().next()).collect()
}

pub fn wifi_list(dev: &str) -> Vec<Network> {
    let known = run("iwctl", &["known-networks", "list"]).map(|o| parse_known(&o)).unwrap_or_default();
    let mut nets = run("iwctl", &["station", dev, "get-networks"]).map(|o| parse_networks(&o, &known)).unwrap_or_default();
    // Strongest first, the connected one on top.
    nets.sort_by(|a, b| b.connected.cmp(&a.connected).then(b.signal.cmp(&a.signal)));
    nets
}

pub fn wifi_refresh(scan: bool) -> Res {
    let dev = wifi_device();
    let Some(d) = dev.clone() else { return Res::Wifi { dev: None, nets: vec![] } };
    if scan {
        let _ = run_timeout("iwctl", &["station", &d, "scan"], 8);
        std::thread::sleep(Duration::from_secs(3));
    }
    Res::Wifi { dev, nets: wifi_list(&d) }
}

pub fn wifi_connect(ssid: &str, pass: Option<&str>) -> Result<String, String> {
    let dev = wifi_device().ok_or("No Wi-Fi adapter found")?;
    let out = match pass {
        Some(p) => run_timeout("iwctl", &["--passphrase", p, "station", &dev, "connect", ssid], 40),
        None => run_timeout("iwctl", &["station", &dev, "connect", ssid], 40),
    };
    match out {
        Ok(_) => Ok(format!("Connected to {ssid}")),
        Err(e) => {
            let e = strip_ansi(&e);
            let low = e.to_lowercase();
            Err(if low.contains("passphrase") || low.contains("authentication") || low.contains("invalid") {
                "That password did not work".into()
            } else if e.trim().is_empty() || low.contains("timed out") {
                "Could not connect (no answer)".into()
            } else {
                format!("Could not connect: {}", e.lines().next().unwrap_or("").trim())
            })
        }
    }
}

// ---- sound ------------------------------------------------------------------------------------

/// `aplay -l` -> playback outputs.
pub fn parse_aplay(out: &str) -> Vec<Output> {
    out.lines()
        .filter_map(|l| {
            let l = l.strip_prefix("card ")?;
            let (card, rest) = l.split_once(':')?;
            let card: u32 = card.trim().parse().ok()?;
            let cname = rest.split_once('[')?.1.split_once(']')?.0.to_string();
            let after = rest.split_once("device ")?.1;
            let (dev, dname) = after.split_once(':')?;
            let dev: u32 = dev.trim().parse().ok()?;
            let dlabel = dname.split_once('[').map(|(_, b)| b.trim_end_matches(']').trim().to_string()).unwrap_or(dname.trim().to_string());
            let dlabel = dlabel.trim_end_matches(|c: char| c == '*' || c.is_whitespace()).to_string();   // (the kernel marks some HDMI ports "HDMI 0 *")
            Some(Output { card, dev, label: format!("{dlabel} ({cname})"), bt: None })
        })
        .collect()
}

/// `/proc/asound/cards` -> (card number, card id): " 0 [PCH            ]: HDA-Intel - HDA Intel PCH".
pub fn parse_card_ids(text: &str) -> Vec<(u32, String)> {
    text.lines()
        .filter_map(|l| {
            let (n, rest) = l.split_once('[')?;
            let id = rest.split_once(']')?.0.trim();
            Some((n.trim().parse().ok()?, id.to_string()))
        })
        .collect()
}

/// The output named in asound.conf: `hw:CARD=<id>,DEV=<n>` (what the Sound screen writes; the id is stable when USB
/// sound cards come and go, the number is not) or an older `hw:<card>,<n>`. None if it is not there or names a card that is
/// not connected.
pub fn parse_asound(conf: &str, cards: &[(u32, String)]) -> Option<(u32, u32)> {
    let line = conf.lines().find(|l| l.contains("slave.pcm"))?;
    let hw = line.split("hw:").nth(1)?;
    let (c, d) = hw.split_once(',')?;
    let dev = d.trim_start_matches("DEV=").trim_matches(|ch: char| !ch.is_ascii_digit()).parse().ok()?;
    let card = match c.trim().strip_prefix("CARD=") {
        Some(id) => cards.iter().find(|(_, i)| i == id)?.0,
        None => c.trim().parse().ok()?,
    };
    Some((card, dev))
}

/// What to play on when nothing was chosen (or the chosen card is gone): the first output that is not a screen's sound
/// (HDMI / DisplayPort), else the first. ALSA's own default is card 0 device 0, which on an AMD laptop is an HDMI card
/// that has no device 0: YARG then says it cannot initialise an audio device.
pub fn best_output(outs: &[Output]) -> Option<&Output> {
    let screen = |o: &Output| {
        let l = o.label.to_lowercase();
        l.contains("hdmi") || l.contains("displayport") || l.contains(" dp")
    };
    outs.iter().find(|o| !screen(o)).or_else(|| outs.first())
}

/// One HDMI/DisplayPort port of a sound card as the kernel's ELD file (`/proc/asound/cardN/eld#C.P`) tells it:
/// Some(screen's name, possibly empty) when a screen that can play sound is plugged in, None when nothing is.
pub fn parse_eld(text: &str) -> Option<String> {
    let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
    let present = field("monitor_present").as_deref() == Some("1");
    let valid = field("eld_valid").as_deref() == Some("1");
    (present && valid).then(|| field("monitor_name").unwrap_or_default())
}

/// The port number in an HDMI output's label ("HDMI 2 (HD-Audio Generic)" -> 2).
pub fn hdmi_port(label: &str) -> Option<u32> {
    label.strip_prefix("HDMI ")?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// Say on each HDMI output whether a screen is plugged in to it: a laptop's graphics chip offers three, and only the one
/// the TV is on makes any sound. `eld(card, port)` is the text of that port's ELD file.
pub fn mark_screens(outs: &mut [Output], eld: &dyn Fn(u32, u32) -> Option<String>) {
    for o in outs.iter_mut().filter(|o| o.bt.is_none()) {
        let Some(port) = hdmi_port(&o.label) else { continue };
        let Some(text) = eld(o.card, port) else { continue };   // (no ELD file: the kernel does not say; leave the name alone)
        let state = match parse_eld(&text) {
            Some(name) if !name.is_empty() => format!("{name} connected"),
            Some(_) => "screen connected".to_string(),
            None => "nothing connected".to_string(),
        };
        o.label = format!("{} - {state}", o.label);
    }
}

fn read_eld(card: u32, port: u32) -> Option<String> {
    let dir = std::fs::read_dir(format!("/proc/asound/card{card}")).ok()?;
    let want = format!(".{port}");
    for e in dir.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with("eld#") && n.ends_with(&want) {
            return std::fs::read_to_string(e.path()).ok();
        }
    }
    None
}

pub fn read_cards() -> Vec<(u32, String)> {
    parse_card_ids(&std::fs::read_to_string("/proc/asound/cards").unwrap_or_default())
}

/// The saved choice if it is still a real output.
pub fn saved_output(outs: &[Output]) -> Option<(u32, u32)> {
    let cur = std::fs::read_to_string(ASOUND).ok().and_then(|c| parse_asound(&c, &read_cards()))?;
    outs.iter().any(|o| (o.card, o.dev) == cur).then_some(cur)
}

/// Before YARG starts: if the saved output is missing, or none was ever chosen, choose one, so YARG's default device exists.
/// A headset is tried first with one second of silence: if it does not answer, the speakers play this time (YARG would wait
/// for a headset that is not answering, and the radio drops). The text says why, for the dashboard.
pub fn ensure_sound() -> Option<String> {
    let outs = run("aplay", &["-l"]).map(|o| parse_aplay(&o)).unwrap_or_default();
    let conf = std::fs::read_to_string(ASOUND).unwrap_or_default();
    let prefer = read_prefer();
    let connected: Vec<String> = if prefer.is_some() { bt_audio_connected().into_iter().map(|(m, _)| m).collect() } else { vec![] };
    match plan_sound(saved_output(&outs), parse_asound_bt(&conf).as_deref(), prefer.as_deref(), &connected, &outs) {
        SoundPlan::Keep | SoundPlan::Nothing => {}
        SoundPlan::Bt(mac) => {
            let _ = ctl_request(&format!("sound-bt {mac}"));
        }
        SoundPlan::Speakers { card, dev, keep_bt } => {
            let _ = ctl_request(&format!("{} {card} {dev}", if keep_bt { "sound-temp" } else { "sound" }));
        }
    }
    let _ = ctl_request("sound-prepare");   // (an HDMI output makes no sound until its digital output is switched on)
    // A headset config written by an older version is not pinned to 44.1 kHz: write it again.
    if let Some(mac) = parse_asound_bt(&std::fs::read_to_string(ASOUND).unwrap_or_default()) {
        if std::fs::read_to_string(ASOUND).unwrap_or_default() != asound_text_bt(&mac) {
            let _ = ctl_request(&format!("sound-bt {mac}"));
        }
    }
    // The headset is the output now: wake its audio link up before YARG asks for it, and do not hand YARG a dead one.
    let conf = std::fs::read_to_string(ASOUND).unwrap_or_default();
    let mac = parse_asound_bt(&conf)?;
    if bt_probe() {
        return None;
    }
    let name = bt_name(&mac);
    let best = best_output(&outs)?;
    let _ = ctl_request(&format!("sound-temp {} {}", best.card, best.dev));
    Some(format!("{name} did not answer, so the speakers play this time. Switch it off and on, or check it on the Bluetooth screen"))
}

/// One second of silence to the default output (a headset): true if it played.
fn bt_probe() -> bool {
    run_timeout("aplay", &["-q", "-D", "default", "-t", "raw", "-f", "S16_LE", "-r", "44100", "-c", "2", "-d", "1", "/dev/zero"], 12).is_ok()
}

/// Wait until the dashboard's own Bluetooth work (the Wii guitar scan, a pairing) is over, so that nothing else uses the radio
/// while YARG and a headset's audio link are starting. Gives up after `secs`.
pub fn bt_quiet(secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if BT_BUSY.try_lock().is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Names of Bluetooth devices seen so far (by address): the main menu's status line must not start `bluetoothctl` every few
/// seconds just to say a name.
static BT_NAMES: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn remember_bt_name(mac: &str, info: &str, fallback: &str) {
    let name = parse_bt_name(info).unwrap_or_else(|| fallback.to_string());
    if name.is_empty() {
        return;
    }
    let mut v = BT_NAMES.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|(m, _)| !m.eq_ignore_ascii_case(mac));
    v.push((mac.to_uppercase(), name));
}

/// A device's name: remembered, or one look at it the first time.
pub fn bt_name(mac: &str) -> String {
    let known = BT_NAMES.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(m, _)| m.eq_ignore_ascii_case(mac)).map(|(_, n)| n.clone());
    if let Some(n) = known {
        return n;
    }
    let info = btctl(&["info", mac], 4).unwrap_or_default();
    remember_bt_name(mac, &info, "headset");
    parse_bt_name(&info).unwrap_or_else(|| "headset".into())
}

/// The headset chosen as the sound output (its address), if any.
pub fn read_prefer() -> Option<String> {
    std::fs::read_to_string(ASOUND_PREFER).ok().map(|t| t.trim().to_uppercase()).filter(|m| crate::ctl::valid_mac(m))
}

#[derive(Debug, PartialEq)]
pub enum SoundPlan {
    Keep,
    Nothing,
    /// Play on this Bluetooth headset (it is connected and preferred).
    Bt(String),
    /// Play on this sound card: `keep_bt` when a Bluetooth headset is still preferred (it is just switched off now).
    Speakers { card: u32, dev: u32, keep_bt: bool },
}

/// What to write before YARG starts, so the default output always exists (YARG says "Failed to initialize audio device" when
/// it does not): a preferred headset when it is connected, else a real sound card.
/// `saved_hw` the sound card asound.conf names if it still exists; `saved_bt` the headset it names; `prefer` the chosen
/// headset; `connected` the headsets connected right now.
pub fn plan_sound(saved_hw: Option<(u32, u32)>, saved_bt: Option<&str>, prefer: Option<&str>, connected: &[String], outs: &[Output]) -> SoundPlan {
    let speakers = |keep_bt: bool| match best_output(outs) {
        Some(o) => SoundPlan::Speakers { card: o.card, dev: o.dev, keep_bt },
        None => SoundPlan::Nothing,
    };
    match prefer {
        Some(mac) if connected.iter().any(|c| c.eq_ignore_ascii_case(mac)) => {
            if saved_bt.is_some_and(|s| s.eq_ignore_ascii_case(mac)) { SoundPlan::Keep } else { SoundPlan::Bt(mac.to_string()) }
        }
        // The headset is off: the speakers play, and the choice is kept for the next time it is on.
        Some(_) => {
            if saved_hw.is_some() && saved_bt.is_none() { SoundPlan::Keep } else { speakers(true) }
        }
        None => {
            if saved_bt.is_some() || saved_hw.is_none() { speakers(false) } else { SoundPlan::Keep }
        }
    }
}

/// The headset asound.conf names as the output (a bluealsa output), if any.
pub fn parse_asound_bt(conf: &str) -> Option<String> {
    conf.lines().find_map(|l| {
        let l = l.trim();
        let v = l.strip_prefix("device")?.trim().trim_matches('"');
        crate::ctl::valid_mac(v).then(|| v.to_uppercase())
    })
}

/// asound.conf for playing on a Bluetooth headset (A2DP through bluealsa). The address was checked by the helper.
pub fn asound_text_bt(mac: &str) -> String {
    format!(
        "# Written by the YARGOS dashboard (Sound screen). Delete this file to return to the default output.\n\
         # The slave is pinned to 44.1 kHz stereo so that `plug` converts whatever a program asks for: a program that opens\n\
         # the output at another rate or channel count makes bluealsa renegotiate the codec with the live headset, which\n\
         # the earbuds did not answer (25 s hang, then the link dropped).\n\
         pcm.!default {{\n    type plug\n    slave {{\n        pcm {{\n            type bluealsa\n            device \"{mac}\"\n            profile \"a2dp\"\n        }}\n        rate 44100\n        channels 2\n        format S16_LE\n    }}\n}}\n"
    )
}

/// Is this `bluetoothctl info` of something that plays sound (headphones, earbuds, a speaker)?
pub fn is_audio_sink(info: &str) -> bool {
    info.lines().any(|l| {
        let l = l.trim();
        (l.starts_with("UUID:") && (l.contains("Audio Sink") || l.contains("0000110b-"))) || (l.starts_with("Icon:") && l.contains("audio-"))
    })
}

/// A device's name from `bluetoothctl info`.
pub fn parse_bt_name(info: &str) -> Option<String> {
    info.lines().find_map(|l| l.trim().strip_prefix("Name:").map(|n| n.trim().to_string())).filter(|n| !n.is_empty())
}

/// The connected Bluetooth audio devices: (address, name).
pub fn bt_audio_connected() -> Vec<(String, String)> {
    if !bt_present() {
        return vec![];
    }
    let macs = btctl(&["devices", "Connected"], 6).map(|o| parse_bt_devices(&o)).unwrap_or_default();
    macs.into_iter()
        .filter_map(|(mac, name)| {
            let info = btctl(&["info", &mac], 6).ok()?;
            remember_bt_name(&mac, &info, &name);
            is_audio_sink(&info).then(|| (mac.to_uppercase(), parse_bt_name(&info).unwrap_or(name)))
        })
        .collect()
}

/// Make this headset the sound output (when it is connected, YARG plays on it).
pub fn sound_select_bt(mac: &str) -> Result<String, String> {
    ctl_request(&format!("sound-bt {mac}")).map_err(|e| format!("Could not save the choice: {e}"))?;
    Ok("Sound output changed to the headset".into())
}

/// `card_id`: the card's id when known (the card number can change between boots, the id does not).
pub fn asound_text(card_id: Option<&str>, card: u32, dev: u32) -> String {
    let (hw, ctl) = match card_id {
        Some(id) => (format!("hw:CARD={id},DEV={dev}"), id.to_string()),
        None => (format!("hw:{card},{dev}"), card.to_string()),
    };
    format!(
        "# Written by the YARGOS dashboard (Sound screen). Delete this file to return to the default output.\n\
         pcm.!default {{\n    type plug\n    slave.pcm \"{hw}\"\n}}\n\
         ctl.!default {{\n    type hw\n    card {ctl}\n}}\n"
    )
}

pub fn parse_scontrols(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| l.split_once("control '")?.1.split_once('\'').map(|(n, _)| n.to_string()))
        .collect()
}

pub fn pick_volume_control(names: &[String]) -> Option<String> {
    ["Master", "PCM", "Speaker", "Headphone", "Digital"].iter().find_map(|w| names.iter().find(|n| n == w).cloned())
}

pub fn parse_percent(out: &str) -> Option<u8> {
    let i = out.find('[')?;
    let j = out[i..].find('%')?;
    out[i + 1..i + j].trim().parse().ok()
}

pub fn sound_refresh() -> Res {
    let mut outputs = run("aplay", &["-l"]).map(|o| parse_aplay(&o)).unwrap_or_default();
    mark_screens(&mut outputs, &read_eld);
    let conf = std::fs::read_to_string(ASOUND).unwrap_or_default();
    // A headset is an output while it is connected; the one in use shows as the current output.
    for (mac, name) in bt_audio_connected() {
        outputs.push(Output { card: 0, dev: 0, label: format!("{name} (Bluetooth)"), bt: Some(mac) });
    }
    let current_bt = parse_asound_bt(&conf).filter(|m| outputs.iter().any(|o| o.bt.as_deref() == Some(m.as_str())));
    let hw: Vec<Output> = outputs.iter().filter(|o| o.bt.is_none()).cloned().collect();
    let current = if current_bt.is_some() { None } else { saved_output(&hw).or_else(|| best_output(&hw).map(|o| (o.card, o.dev))) };
    let volume = match &current_bt {
        Some(mac) => bt_volume_get(mac).map(|p| (BT_VOLUME, p)),
        None => current.and_then(|(card, _)| card_volume(card).map(|(p, _)| (card, p))),
    };
    Res::Sound { outputs, current, current_bt, volume }
}

pub fn sound_select(card: u32, dev: u32) -> Result<String, String> {
    ctl_request(&format!("sound {card} {dev}")).map_err(|e| format!("Could not save the choice: {e}"))?;
    Ok("Sound output changed".into())
}

pub fn sound_volume(card: u32, pct: u8) {
    if card == BT_VOLUME {
        if let Some(mac) = current_bt() {
            bt_volume_set(&mac, pct);
        }
        return;
    }
    set_card_volume(card, pct);
}

// ---- volume: the sound card's mixer, or the Bluetooth headset (how phones and PCs do it: the computer owns the level) ------

/// The headset the sound is going to now, if any.
fn current_bt() -> Option<String> {
    parse_asound_bt(&std::fs::read_to_string(ASOUND).unwrap_or_default())
}

/// The card the sound is going to now (the saved one, else the best there is).
fn current_card() -> Option<u32> {
    let outs = run("aplay", &["-l"]).map(|o| parse_aplay(&o)).unwrap_or_default();
    saved_output(&outs).map(|(c, _)| c).or_else(|| best_output(&outs).map(|o| o.card))
}

/// `amixer sget` -> (percent, muted) of the first channel that has a level.
pub fn parse_mixer_level(out: &str) -> Option<(u8, bool)> {
    let line = out.lines().find(|l| l.contains('[') && l.contains("%]"))?;
    let pct = parse_percent(line)?;
    Some((pct.min(100), line.contains("[off]")))
}

/// The other playback controls of a sound card that must be open (full, on) so that the one control the slider moves is
/// the only thing deciding the loudness: on many laptops "Speaker", "Headphone" and "PCM" each have their own level.
pub fn secondary_controls(names: &[String], knob: &str) -> Vec<String> {
    ["Speaker", "Headphone", "PCM", "Front", "Line Out", "Digital"].iter().filter(|w| **w != knob && names.iter().any(|n| n == *w)).map(|w| w.to_string()).collect()
}

fn card_knob(card: u32) -> Option<(String, Vec<String>)> {
    let names = parse_scontrols(&run("amixer", &["-c", &card.to_string(), "scontrols"]).ok()?);
    let knob = pick_volume_control(&names)?;
    let others = secondary_controls(&names, &knob);
    Some((knob, others))
}

pub fn card_volume(card: u32) -> Option<(u8, bool)> {
    let (knob, _) = card_knob(card)?;
    parse_mixer_level(&run("amixer", &["-c", &card.to_string(), "sget", &knob]).ok()?)
}

static OPENED_CARDS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// Set a card's level (and unmute it when raised above zero). The first time for a card, its other controls are opened fully.
pub fn set_card_volume(card: u32, pct: u8) -> bool {
    let Some((knob, others)) = card_knob(card) else { return false };
    let c = card.to_string();
    {
        let mut seen = OPENED_CARDS.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&card) {
            seen.push(card);
            for o in &others {
                let _ = run("amixer", &["-c", &c, "-q", "sset", o, "100%", "unmute"]);
            }
        }
    }
    let level = format!("{pct}%");
    let mut args = vec!["-c", c.as_str(), "-q", "sset", knob.as_str(), level.as_str()];
    if pct > 0 {
        args.push("unmute");
    }
    run("amixer", &args).is_ok()
}

/// Mute or unmute a card (the switch, not the level).
pub fn set_card_mute(card: u32, mute: bool) -> bool {
    let Some((knob, _)) = card_knob(card) else { return false };
    run("amixer", &["-c", &card.to_string(), "-q", "sset", &knob, if mute { "mute" } else { "unmute" }]).is_ok()
}

/// `bluealsa-cli list-pcms` -> the path of this headset's A2DP output (".../dev_08_DF_1F_AA_BB_CC/a2dpsrc/sink").
pub fn parse_bt_pcm_path(list: &str, mac: &str) -> Option<String> {
    let dev = format!("dev_{}", mac.to_uppercase().replace(':', "_"));
    list.lines().map(str::trim).find(|l| l.to_uppercase().contains(&dev.to_uppercase()) && l.contains("a2dpsrc")).map(str::to_string)
}

/// `bluealsa-cli volume PATH` output ("Volume: L: 127 R: 127", as `info` prints it) -> percent (A2DP levels are 0..=127).
pub fn parse_bt_volume(out: &str) -> Option<u8> {
    let mut words = out.split_whitespace();
    while let Some(w) = words.next() {
        if w == "L:" {
            let v: u32 = words.next()?.parse().ok().filter(|v| *v <= 127)?;
            return Some(((v * 100 + 63) / 127) as u8);
        }
    }
    None
}

fn bt_pcm(mac: &str) -> Option<String> {
    parse_bt_pcm_path(&run("bluealsa-cli", &["list-pcms"]).ok()?, mac)
}

pub fn bt_volume_get(mac: &str) -> Option<u8> {
    parse_bt_volume(&run("bluealsa-cli", &["volume", &bt_pcm(mac)?]).ok()?)
}

/// Set the headset's level. It is bluealsa's software volume (works with every headset; the headset's own buttons still work
/// on top of it). A headset that is not connected has no PCM: nothing happens.
pub fn bt_volume_set(mac: &str, pct: u8) -> bool {
    let Some(path) = bt_pcm(mac) else { return false };
    let v = (pct.min(100) as u32 * 127 + 50) / 100;
    run("bluealsa-cli", &["volume", &path, &v.to_string()]).is_ok()
}

/// The level of whatever the sound goes to now, as the volume keys show it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VolumeNow {
    pub pct: u8,
    pub muted: bool,
}

const PREMUTE: &str = "/run/yargos-volume-before-mute";

pub fn volume_now() -> Option<VolumeNow> {
    if let Some(mac) = current_bt() {
        let pct = bt_volume_get(&mac)?;
        // A headset has no mute switch here: "muted" is level zero with the old level remembered.
        return Some(VolumeNow { pct, muted: pct == 0 && std::path::Path::new(PREMUTE).exists() });
    }
    card_volume(current_card()?).map(|(pct, muted)| VolumeNow { pct, muted })
}

/// A step of the volume keys (+5 / -5 percent); raising unmutes. None when this output has no volume control.
pub fn volume_change(delta: i32) -> Option<VolumeNow> {
    let now = volume_now()?;
    let pct = (now.pct as i32 + delta).clamp(0, 100) as u8;
    if let Some(mac) = current_bt() {
        let _ = std::fs::remove_file(PREMUTE);
        return bt_volume_set(&mac, pct).then_some(VolumeNow { pct, muted: false });
    }
    let card = current_card()?;
    set_card_volume(card, pct).then_some(VolumeNow { pct, muted: pct == 0 })
}

pub fn volume_toggle_mute() -> Option<VolumeNow> {
    let now = volume_now()?;
    if let Some(mac) = current_bt() {
        if now.muted {
            let back: u8 = std::fs::read_to_string(PREMUTE).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(50);
            let _ = std::fs::remove_file(PREMUTE);
            return bt_volume_set(&mac, back).then_some(VolumeNow { pct: back, muted: false });
        }
        let _ = std::fs::write(PREMUTE, now.pct.to_string());
        return bt_volume_set(&mac, 0).then_some(VolumeNow { pct: 0, muted: true });
    }
    let card = current_card()?;
    set_card_mute(card, !now.muted).then_some(VolumeNow { pct: now.pct, muted: !now.muted })
}

/// The report pages of SYSTEM > Diagnostics: (title, helper word).
pub const DIAG_PAGES: [(&str, &str); 5] = [("BLUETOOTH", "diag-bluetooth"), ("SOUND", "diag-sound"), ("YARG", "diag-yarg"), ("SYSTEM", "diag-system"), ("KEYBOARD TEST", "diag-keys")];

/// One report page as lines of text (the helper streams them back; a failure is a line saying so).
pub fn diag_report(page: usize) -> Vec<String> {
    let word = DIAG_PAGES[page.min(DIAG_PAGES.len() - 1)].1;
    let Ok(mut s) = std::os::unix::net::UnixStream::connect(CTL_SOCKET) else { return vec!["cannot reach the system helper".into()] };
    s.set_read_timeout(Some(Duration::from_secs(25))).ok();
    if s.write_all(format!("{word}\n").as_bytes()).is_err() {
        return vec!["cannot ask the system helper".into()];
    }
    let mut text = String::new();
    let _ = s.read_to_string(&mut text);
    let lines: Vec<String> = text.lines().map(|l| strip_ansi(l).chars().filter(|c| !c.is_control()).collect::<String>()).filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() { vec!["(nothing to show)".into()] } else { lines }
}

/// Ask the system to keep the mixer settings across a power cut (the helper runs `alsactl store`).
pub fn volume_save() {
    let _ = ctl_request("volume-save");
}

/// `yargos-home volume get|up|down|mute`: what the volume keys do, from a shell (diagnostics and tests).
pub fn volume_cli(arg: &str) -> i32 {
    let r = match arg {
        "up" => volume_change(5),
        "down" => volume_change(-5),
        "mute" => volume_toggle_mute(),
        _ => volume_now(),
    };
    let target = match (current_bt(), current_card()) {
        (Some(m), _) => format!("headset {m}"),
        (None, Some(c)) => format!("card {c}"),
        _ => "nothing".into(),
    };
    match r {
        Some(v) => println!("volume {}%{} ({target})", v.pct, if v.muted { " muted" } else { "" }),
        None => println!("no volume control ({target})"),
    }
    0
}

pub fn wav_bytes(secs: f32) -> Vec<u8> {
    let rate = 48_000u32;
    let n = (rate as f32 * secs) as usize;
    let mut data = Vec::with_capacity(n * 4);
    for i in 0..n {
        let t = i as f32 / rate as f32;
        let fade = (t / 0.05).min(1.0).min(((secs - t) / 0.15).max(0.0)).min(1.0);
        let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.35 * fade * i16::MAX as f32) as i16;
        data.extend_from_slice(&s.to_le_bytes());
        data.extend_from_slice(&s.to_le_bytes());
    }
    let mut w = Vec::new();
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 4).to_le_bytes());
    w.extend_from_slice(&4u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(data.len() as u32).to_le_bytes());
    w.extend_from_slice(&data);
    w
}

pub fn sound_test() -> Result<String, String> {
    let path = "/tmp/yargos-test.wav";
    std::fs::write(path, wav_bytes(1.0)).map_err(|e| e.to_string())?;
    let _ = ctl_request("sound-prepare");
    run_timeout("aplay", &["-q", path], 10).map(|_| "Played a test sound".into()).map_err(|e| format!("Could not play sound: {e}"))
}

// ---- bluetooth --------------------------------------------------------------------------------

pub fn parse_bt_devices(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("Device ")?;
            let (mac, name) = rest.split_once(' ').unwrap_or((rest, ""));
            Some((mac.to_string(), name.trim().to_string()))
        })
        .collect()
}

pub fn parse_bt_info(out: &str) -> (bool, bool) {
    let flag = |k: &str| out.lines().any(|l| l.trim() == format!("{k}: yes"));
    (flag("Paired") || flag("Bonded") || flag("Trusted"), flag("Connected"))
}

fn is_mac_like(name: &str) -> bool {
    name.len() == 17 && name.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

pub fn bt_present() -> bool {
    std::fs::read_dir("/sys/class/bluetooth").map(|d| d.count() > 0).unwrap_or(false)
}

fn btctl(args: &[&str], secs: u64) -> Result<String, String> {
    run_timeout("bluetoothctl", args, secs)
}

/// Devices that share a name (every Wii guitar is "Nintendo RVL-CNT-01") get the end of their Bluetooth address added,
/// "Nintendo RVL-CNT-01 (D4)": it never changes for a device and is printed on the sticker inside a Wiimote's battery bay.
/// Wiimotes always get it, so a guitar's name does not change when a second one turns up; other devices only when
/// another one has the same name. If two tags would be equal, more of the address is used for that name.
pub fn tag_duplicates(devs: &mut [BtDevice]) {
    let mut groups: std::collections::HashMap<String, Vec<usize>> = std::collections::HashMap::new();
    for (i, d) in devs.iter().enumerate() {
        groups.entry(d.name.clone()).or_default().push(i);
    }
    for (name, idx) in groups {
        if idx.len() < 2 && !devs[idx[0]].is_wiimote() {
            continue;
        }
        let tail = |mac: &str, n: usize| -> String {
            let parts: Vec<&str> = mac.split(':').collect();
            parts[parts.len().saturating_sub(n)..].join(":").to_uppercase()
        };
        let n = (1..=6).find(|&n| {
            let mut tags: Vec<String> = idx.iter().map(|&i| tail(&devs[i].mac, n)).collect();
            tags.sort();
            tags.dedup();
            tags.len() == idx.len()
        });
        for &i in &idx {
            devs[i].name = format!("{name} ({})", tail(&devs[i].mac, n.unwrap_or(6)));
        }
    }
}

pub fn bt_list() -> Res {
    if !bt_present() {
        return Res::Bt { present: false, devs: vec![] };
    }
    let devs = btctl(&["devices"], 6).map(|o| parse_bt_devices(&o)).unwrap_or_default();
    let mut out: Vec<BtDevice> = devs
        .into_iter()
        .map(|(mac, name)| {
            // One look at the device gives all of it: each `bluetoothctl` start is work for the controller.
            let info = btctl(&["info", &mac], 6).unwrap_or_default();
            remember_bt_name(&mac, &info, &name);
            let (paired, connected) = parse_bt_info(&info);
            // A Wiimote counts as ready only once its guitar bridge is running.
            let ready = !(connected && name.starts_with("Nintendo RVL")) || wii_bridge_ready(&mac);
            let (battery, battery_low) = if connected && name.starts_with("Nintendo RVL") { wii_battery(&mac).map(|b| (Some(b.percent), b.is_low())).unwrap_or((None, false)) } else { (None, false) };
            let audio = is_audio_sink(&info);
            BtDevice { mac, name, paired, connected, ready, battery, battery_low, audio }
        })
        .filter(|d| d.paired || !is_mac_like(&d.name))
        .collect();
    tag_duplicates(&mut out);
    out.sort_by(|a, b| (b.connected, b.paired).cmp(&(a.connected, a.paired)).then(a.name.cmp(&b.name)));
    Res::Bt { present: true, devs: out }
}

/// One Bluetooth job at a time: the automatic Wiimote connect and the Bluetooth screen must not fight over the adapter.
static BT_BUSY: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn bt_scan() -> Res {
    let _busy = BT_BUSY.lock().unwrap_or_else(|e| e.into_inner());
    if bt_present() {
        let _ = btctl(&["power", "on"], 6);
        let _ = btctl(&["--timeout", "12", "scan", "on"], 20);
    }
    bt_list()
}

/// A HID device's uevent -> its address (lowercase, possibly empty) if it is a Wiimote (bus 0005 = Bluetooth).
pub fn parse_wiimote_uevent(uevent: &str) -> Option<String> {
    let is_wiimote = uevent.lines().any(|l| {
        let l = l.to_uppercase();
        l.starts_with("HID_ID=0005:0000057E:00000306") || l.starts_with("HID_ID=0005:0000057E:00000330")
    });
    is_wiimote.then(|| uevent.lines().find_map(|l| l.strip_prefix("HID_UNIQ=")).unwrap_or("").trim().to_lowercase())
}

/// A Wiimote's batteries as the bridge last wrote them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WiiBattery {
    pub percent: u8,
    pub low: bool,
}

/// Below this the batteries count as low even if the Wiimote has not raised its own flag.
const LOW_PERCENT: u8 = 15;

impl WiiBattery {
    pub fn is_low(&self) -> bool {
        self.low || self.percent <= LOW_PERCENT
    }
}

/// The bridge's battery file ("<percent> <low 0|1>").
pub fn parse_battery(text: &str) -> Option<WiiBattery> {
    let mut f = text.split_whitespace();
    let percent: u8 = f.next()?.parse().ok().filter(|p| *p <= 100)?;
    let low = match f.next()? {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    Some(WiiBattery { percent, low })
}

/// The batteries of the Wiimote with this address (None until it has answered a status request).
pub fn wii_battery(mac: &str) -> Option<WiiBattery> {
    let mac = mac.to_lowercase();
    wiimote_hidraws().into_iter().filter(|(_, uniq)| uniq.is_empty() || *uniq == mac).find_map(|(node, _)| {
        parse_battery(&std::fs::read_to_string(format!("/run/yargos-bridge/battery-{node}")).ok()?)
    })
}

/// "Wii guitar (D4)": how a guitar is named in warnings, by the end of its address like the Bluetooth list does.
pub fn guitar_label(mac: &str) -> String {
    let tail = mac.rsplit(':').next().unwrap_or(mac).to_uppercase();
    format!("Wii guitar ({tail})")
}

/// Every Wii guitar that has told its batteries: (address, batteries).
pub fn wii_batteries() -> Vec<(String, WiiBattery)> {
    wiimote_hidraws()
        .into_iter()
        .filter_map(|(node, uniq)| {
            let b = parse_battery(&std::fs::read_to_string(format!("/run/yargos-bridge/battery-{node}")).ok()?)?;
            Some((uniq, b))
        })
        .collect()
}

/// Guitars whose batteries ran low since the last look: each is announced once, and again only after its batteries
/// were changed or charged (back above 40%). `announced` is the memory between looks.
pub fn newly_low(announced: &mut std::collections::HashMap<String, bool>, now: &[(String, WiiBattery)]) -> Vec<String> {
    announced.retain(|mac, _| now.iter().any(|(m, _)| m == mac));
    let mut out = vec![];
    for (mac, b) in now {
        let was = announced.entry(mac.clone()).or_insert(false);
        if b.is_low() && !*was {
            *was = true;
            out.push(format!("{} {}%", guitar_label(mac), b.percent));
        } else if !b.is_low() && b.percent >= 40 {
            *was = false;
        }
    }
    out
}

/// The lines for guitars whose batteries are low ("Wii guitar (D4) 12%").
pub fn low_battery_lines() -> Vec<String> {
    wii_batteries().into_iter().filter(|(_, b)| b.is_low()).map(|(mac, b)| format!("{} {}%", guitar_label(&mac), b.percent)).collect()
}

fn wiimote_hidraws() -> Vec<(String, String)> {
    let Ok(dir) = std::fs::read_dir("/sys/class/hidraw") else { return vec![] };
    dir.filter_map(|e| e.ok())
        .filter_map(|e| {
            let uevent = std::fs::read_to_string(e.path().join("device/uevent")).ok()?;
            Some((e.file_name().to_string_lossy().to_string(), parse_wiimote_uevent(&uevent)?))
        })
        .collect()
}

/// The bridge runs AND its guitar answered (the bridge drops /run/yargos-bridge/ready-<node> once it streams): a bridge
/// that is merely up while the Wiimote never replied is not a working guitar.
fn bridge_active(node: &str) -> bool {
    std::path::Path::new(&format!("/run/yargos-bridge/ready-{node}")).exists()
        && Command::new("systemctl").args(["is-active", "--quiet", &format!("yargos-bridge-wii@{node}.service")]).status().map(|s| s.success()).unwrap_or(false)
}

/// Is the guitar bridge running for the Wiimote with this address? (If the kernel does not say which Wiimote a
/// device is, any running bridge counts.)
pub fn wii_bridge_ready(mac: &str) -> bool {
    let mac = mac.to_lowercase();
    wiimote_hidraws().iter().any(|(node, uniq)| (uniq.is_empty() || *uniq == mac) && bridge_active(node))
}

/// `yargos-home wiicheck [address]`: what the launcher sees of Wiimotes and their bridges (diagnostics).
pub fn wiicheck(mac: Option<&str>) -> i32 {
    let nodes = wiimote_hidraws();
    if nodes.is_empty() {
        println!("no Wiimote HID devices");
    }
    for (node, uniq) in &nodes {
        let battery = std::fs::read_to_string(format!("/run/yargos-bridge/battery-{node}")).ok().and_then(|t| parse_battery(&t));
        println!("{node}  address '{uniq}'  bridge active: {}  battery: {}", bridge_active(node), match battery {
            Some(b) => format!("{}%{}", b.percent, if b.is_low() { " (low)" } else { "" }),
            None => "not told yet".into(),
        });
    }
    if let Some(m) = mac {
        println!("ready for {m}: {}", wii_bridge_ready(m));
    }
    0
}

/// Has the Wiimote with this address shown up as a HID device? `before` is how many Wiimote HID devices there were
/// when we started: if the kernel does not name the Wiimote, one more than that counts. (Any Wiimote at all is not
/// enough: with one guitar already connected the second would be declared connected at once.)
fn wiimote_hid_present(mac: &str, before: usize) -> bool {
    let mac = mac.to_lowercase();
    let nodes = wiimote_hidraws();
    nodes.iter().any(|(_, uniq)| *uniq == mac) || (nodes.iter().any(|(_, uniq)| uniq.is_empty()) && nodes.len() > before)
}

pub fn bt_connect(d: &BtDevice) -> Result<String, String> {
    let _busy = BT_BUSY.lock().unwrap_or_else(|e| e.into_inner());
    let _ = btctl(&["power", "on"], 6);
    if d.is_wiimote() {
        return wiimote_connect(d);
    }
    if d.audio {
        return bt_connect_audio(d);
    }
    let _ = btctl(&["pair", &d.mac], 25);
    let _ = btctl(&["trust", &d.mac], 6);
    btctl(&["connect", &d.mac], 20)
        .map(|_| format!("{} connected", d.name))
        .map_err(|_| format!("Could not connect {}. Put it in pairing mode and try again", d.name))
}

/// Pair (if needed), trust and connect a headset, then make it the sound output. One `bluetoothctl` session with an agent
/// registered: a one-shot `bluetoothctl pair` has no agent, and earbuds' pairing is refused halfway ("paired" but never
/// connected). The address was checked as it came from BlueZ; it is checked again here because it is put in a command.
fn bt_connect_audio(d: &BtDevice) -> Result<String, String> {
    if !crate::ctl::valid_mac(&d.mac) {
        return Err("That is not a Bluetooth address".into());
    }
    let m = &d.mac;
    let pair = if d.paired { String::new() } else { format!("echo 'pair {m}'; sleep 14; ") };
    let script = format!("(echo 'agent NoInputNoOutput'; echo 'default-agent'; {pair}echo 'trust {m}'; echo 'connect {m}'; sleep 12; echo quit) | bluetoothctl");
    let out = run_timeout("sh", &["-c", &script], 70).unwrap_or_else(|e| e);
    let info = btctl(&["info", m], 6).unwrap_or_default();
    let (paired, connected) = parse_bt_info(&info);
    if connected {
        sound_select_bt(&m.to_uppercase())?;
        return Ok(format!("{} connected, and now the sound output (change it on the Sound screen)", d.name));
    }
    let why = bt_failure(&out);
    Err(if paired {
        format!("{} is paired but its sound connection did not start{}. Switch it off and on (or put it back in pairing mode) and try again.", d.name, why)
    } else {
        format!("Could not pair {}{}. Put it in pairing mode (its light flashes) next to the computer and try again.", d.name, why)
    })
}

/// The last "Failed to ..." line of a `bluetoothctl` session, in words (": <reason>"), or nothing.
pub fn bt_failure(out: &str) -> String {
    let Some(line) = strip_ansi(out).lines().rev().find_map(|l| l.find("Failed to").map(|i| l[i..].trim().to_string())) else { return String::new() };
    let reason = if line.contains("profile-unavailable") {
        "the headset's sound profile is not available".to_string()
    } else if line.contains("AuthenticationFailed") || line.contains("AuthenticationRejected") || line.contains("AuthenticationCanceled") {
        "the headset refused the pairing".to_string()
    } else if line.contains("AlreadyExists") {
        "it was already paired".to_string()
    } else if line.contains("page-timeout") || line.contains("ConnectionAttemptFailed") || line.contains("Timeout") {
        "it did not answer (is it switched on and close?)".to_string()
    } else {
        line.trim_start_matches("Failed to ").to_string()
    };
    format!(": {reason}")
}

fn wiimote_connect(d: &BtDevice) -> Result<String, String> {
    {
        // A Wiimote in 1+2 mode is connectable for a short time and never bonds: trust, then keep
        // trying to connect until its HID device appears.
        let _ = btctl(&["trust", &d.mac], 6);
        let before = wiimote_hidraws().len();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            let _ = btctl(&["connect", &d.mac], 8);
            std::thread::sleep(Duration::from_secs(1));
            if wiimote_hid_present(&d.mac, before) {
                break;
            }
        }
        if !wiimote_hid_present(&d.mac, before) {
            return Err("The Wiimote did not connect. Hold 1+2 on it until its lights flash: it connects by itself.".into());
        }
        // The HID device appearing is not enough: the bridge that turns it into a guitar has to be running, and
        // to stay up. Bluetooth alone happily reports "connected" for a Wiimote that is not really usable.
        let start = Instant::now();
        let mut up_since: Option<Instant> = None;
        while start.elapsed() < Duration::from_secs(12) {
            if wii_bridge_ready(&d.mac) {
                if up_since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(2) {
                    return Ok("Wiimote ready: the guitar bridge is running".into());
                }
            } else {
                up_since = None;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let _ = btctl(&["disconnect", &d.mac], 6);
        Err("The Wiimote connected, but it is NOT ready: the guitar did not answer. Press 1+2 on it again: it connects by itself.".into())
    }
}

/// What `bluetoothctl scan on` printed -> the addresses of the Nintendo controllers that answered. `known` is
/// (address, name) of the devices BlueZ already has: a repeat sighting prints only the address.
pub fn parse_scan_wiimotes(scan: &str, known: &[(String, String)]) -> Vec<String> {
    let mut names: std::collections::HashMap<String, String> = known.iter().map(|(m, n)| (m.to_uppercase(), n.clone())).collect();
    let mut seen: Vec<String> = vec![];
    for line in strip_ansi(scan).lines() {
        let Some(at) = line.find("[NEW]").or_else(|| line.find("[CHG]")) else { continue };
        let line = &line[at..];
        let new = line.starts_with("[NEW]");
        let Some(rest) = line.split_once("Device ").map(|x| x.1) else { continue };
        let (mac, tail) = rest.split_once(' ').unwrap_or((rest, ""));
        if !mac.contains(':') {
            continue;
        }
        let mac = mac.to_uppercase();
        let name = tail.strip_prefix("Name: ").or_else(|| tail.strip_prefix("Alias: ")).or(if new { Some(tail) } else { None });
        if let Some(n) = name {
            names.insert(mac.clone(), n.trim().to_string());
        }
        if !seen.contains(&mac) {
            seen.push(mac);
        }
    }
    seen.into_iter().filter(|m| names.get(m).is_some_and(|n| n.starts_with("Nintendo RVL-CNT"))).collect()
}

pub enum WiiAuto {
    Nothing,
    Connected(String),
    Failed(String),
}

/// One round of the automatic Wiimote connect: listen for a few seconds, and connect any Nintendo controller that is
/// calling (1+2 held) and is not connected yet. Skips the round if the Bluetooth screen is using the adapter.
static BT_POWERED: AtomicBool = AtomicBool::new(false);

pub fn wii_auto_step() -> WiiAuto {
    if SCAN_PAUSES.load(Ordering::Relaxed) > 0 {
        return WiiAuto::Nothing;
    }
    let Ok(_busy) = BT_BUSY.try_lock() else { return WiiAuto::Nothing };
    // (switched on once: every extra `bluetoothctl` start is work for the controller)
    if !BT_POWERED.swap(true, Ordering::Relaxed) {
        let _ = btctl(&["power", "on"], 6);
    }
    let known = btctl(&["devices"], 6).map(|o| parse_bt_devices(&o)).unwrap_or_default();
    let scan = match btctl(&["--timeout", "5", "scan", "on"], 12) {
        Ok(t) | Err(t) => t,
    };
    for mac in parse_scan_wiimotes(&scan, &known) {
        let connected = btctl(&["info", &mac], 6).map(|o| parse_bt_info(&o).1).unwrap_or(false);
        if connected {
            continue;
        }
        let name = known.iter().find(|(m, _)| m.eq_ignore_ascii_case(&mac)).map(|(_, n)| n.clone()).unwrap_or_else(|| "Nintendo RVL-CNT-01".into());
        let d = BtDevice { mac, name, paired: false, connected: false, ready: false, battery: None, battery_low: false, audio: false };
        return match wiimote_connect(&d) {
            Ok(m) => WiiAuto::Connected(m),
            Err(e) => WiiAuto::Failed(e),
        };
    }
    WiiAuto::Nothing
}

pub fn bt_forget(mac: &str) -> Result<String, String> {
    btctl(&["remove", mac], 8).map(|_| "Device forgotten".into())
}

// ---- YARG updates -----------------------------------------------------------------------------

fn apps() -> String {
    format!("{DATA}/apps/yarg")
}

fn link_target(name: &str) -> Option<String> {
    std::fs::read_link(format!("{}/{name}", apps())).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
}

pub fn read_auto_update() -> bool {
    std::fs::read_to_string(format!("{DATA}/yargos.conf"))
        .map(|c| !c.lines().any(|l| l.trim() == "AUTO_UPDATE=no"))
        .unwrap_or(true)
}

/// Set `KEY=yes|no` in /data/yargos.conf, keeping the other lines.
fn write_conf_flag(key: &str, on: bool) -> Result<(), String> {
    write_conf_value(key, if on { "yes" } else { "no" })
}

/// Set `KEY=value` in /data/yargos.conf, keeping the other lines.
fn write_conf_value(key: &str, value: &str) -> Result<(), String> {
    let path = format!("{DATA}/yargos.conf");
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let prefix = format!("{key}=");
    let mut lines: Vec<String> = old.lines().filter(|l| !l.trim().starts_with(&prefix)).map(String::from).collect();
    lines.push(format!("{key}={value}"));
    std::fs::write(&path, lines.join("\n") + "\n").map_err(|e| e.to_string())
}

pub fn write_auto_update(on: bool) -> Result<String, String> {
    write_conf_flag("AUTO_UPDATE", on)?;
    Ok(format!("Automatic updates {}", if on { "on" } else { "off" }))
}

/// Does YARG get one song source per drive folder? (Default yes: only an explicit AUTO_SONG_SOURCES=no turns it off.)
pub fn read_auto_songs() -> bool {
    std::fs::read_to_string(format!("{DATA}/yargos.conf")).map(|c| !c.lines().any(|l| l.trim() == "AUTO_SONG_SOURCES=no")).unwrap_or(true)
}

pub fn write_auto_songs(on: bool) -> Result<String, String> {
    write_conf_flag("AUTO_SONG_SOURCES", on)?;
    Ok(format!("Adding song folders to YARG is {}; it applies the next time YARG starts", if on { "on" } else { "off" }))
}

pub fn upd_info(prev: &UpdInfo) -> UpdInfo {
    UpdInfo {
        installed: link_target("current").unwrap_or_default(),
        previous: link_target("previous"),
        auto: read_auto_update(),
        ..prev.clone()
    }
}

/// `yargos-update check` output -> (latest version if known, update available).
pub fn parse_check(out: &str) -> (Option<String>, bool) {
    let latest = out.split("latest ").nth(1).map(|r| r.split(|c: char| c == ',' || c.is_whitespace()).next().unwrap_or("").trim().to_string()).filter(|s| !s.is_empty());
    (latest, out.contains("update available"))
}

fn clean_log(out: &str) -> Vec<String> {
    out.lines().map(|l| l.trim().trim_start_matches("yargos-update: ").to_string()).filter(|l| !l.is_empty() && !l.contains('%') && !l.starts_with("Dload") && !l.starts_with("PROGRESS") && !l.starts_with("STEP")).collect()
}

pub fn upd_check(prev: &UpdInfo) -> UpdInfo {
    let mut u = upd_info(prev);
    match run_timeout("yargos-update", &["check"], 40) {
        Ok(out) => {
            let (latest, available) = parse_check(&out);
            u.latest = latest;
            u.available = available;
            u.log = clean_log(&out);
        }
        Err(e) => {
            u.log = vec!["Could not reach the update server. Check your network connection.".into()];
            u.log.extend(clean_log(&e).into_iter().take(2));
        }
    }
    u
}

/// One line of `yargos-update` output.
#[derive(Debug, PartialEq)]
pub enum UpdLine {
    Progress(u32),
    Unpack(u32),
    Step(String),
    Text(String),
}

pub fn parse_update_line(line: &str) -> UpdLine {
    let t = line.trim().trim_start_matches("yargos-update: ").trim_start_matches("yargos-os-update: ");
    if let Some(n) = t.strip_prefix("PROGRESS ").and_then(|n| n.trim().parse::<u32>().ok()) {
        UpdLine::Progress(n.min(100))
    } else if let Some(n) = t.strip_prefix("UNPACK ").and_then(|n| n.trim().parse::<u32>().ok()) {
        UpdLine::Unpack(n.min(100))
    } else if let Some(step) = t.strip_prefix("STEP ") {
        UpdLine::Step(step.trim().to_string())
    } else {
        UpdLine::Text(t.to_string())
    }
}

/// Run `yargos-update ARGS`, reporting what it is doing ("Downloading YARG… 40%") while it runs.
/// Ok with its messages, or Err with them when it failed.
fn update_stream(args: &[&str], mut on_progress: impl FnMut(String)) -> Result<Vec<String>, Vec<String>> {
    CANCELLED.store(false, Ordering::Relaxed);
    // Its own process group, so cancelling stops curl and unzip with it.
    let mut child = Command::new("sh")
        .args(["-c", "exec yargos-update \"$@\" 2>&1", "sh"])
        .args(args)
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| vec![format!("yargos-update: {e}")])?;
    UPDATE_PID.store(child.id(), Ordering::Relaxed);
    let mut text = vec![];
    if let Some(out) = child.stdout.take() {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            match parse_update_line(&line) {
                UpdLine::Progress(n) => on_progress(format!("Downloading YARG\u{2026} {n}%")),
                UpdLine::Unpack(n) => on_progress(format!("Unpacking YARG\u{2026} {n}%")),
                UpdLine::Step(s) if s == "unpacking" => on_progress("Unpacking YARG\u{2026}".into()),
                UpdLine::Step(s) if s == "checking" => on_progress("Checking YARG\u{2026}".into()),
                UpdLine::Step(_) => {}
                UpdLine::Text(t) if !t.is_empty() => text.push(t),
                UpdLine::Text(_) => {}
            }
        }
    }
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    UPDATE_PID.store(0, Ordering::Relaxed);
    if ok { Ok(text) } else { Err(text) }
}

static UPDATE_PID: AtomicU32 = AtomicU32::new(0);
static CANCELLED: AtomicBool = AtomicBool::new(false);

/// Stop the running `yargos-update` (and the download or unpacking under it); it cleans up after itself.
pub fn update_cancel() {
    CANCELLED.store(true, Ordering::Relaxed);
    let pid = UPDATE_PID.load(Ordering::Relaxed);
    if pid != 0 {
        let _ = Command::new("kill").args(["-TERM", "--", &format!("-{pid}")]).status();
    }
}

/// The last message of a failed run, in words for the screen.
pub fn update_error(lines: &[String]) -> String {
    if CANCELLED.load(Ordering::Relaxed) {
        return "Installation cancelled. Nothing was changed.".into();
    }
    let last = lines.last().cloned().unwrap_or_else(|| "it did not finish".into());
    if last.contains("offline") || last.contains("could not read the latest release") {
        "Could not reach the internet. Connect Wi-Fi under SYSTEM > Wi-Fi, and try again.".into()
    } else {
        last
    }
}

pub fn upd_apply(on_progress: impl FnMut(String)) -> Result<String, String> {
    match update_stream(&["apply"], on_progress) {
        Ok(out) => Ok(if out.iter().any(|l| l.starts_with("installed ")) { "Installed. Choose PLAY YARG to use it".into() } else { "You are up to date".into() }),
        Err(e) => Err(update_error(&e)),
    }
}

/// First install of YARG: downloaded from GitHub, or from a release zip (a full path) when there is no internet.
pub fn yarg_install(zip: Option<&str>, on_progress: impl FnMut(String)) -> Result<String, String> {
    let r = match zip {
        Some(z) => update_stream(&["install-zip", z], on_progress),
        None => update_stream(&["install"], on_progress),
    };
    r.map(|_| "YARG is installed. Choose PLAY YARG".to_string()).map_err(|e| update_error(&e))
}

/// YARG release zips on the song drive.
pub fn yarg_zips() -> Vec<String> {
    run("yargos-update", &["find-zip"]).map(|o| o.lines().map(|l| l.trim().to_string()).filter(|l| l.starts_with('/')).collect()).unwrap_or_default()
}

pub fn upd_rollback() -> Result<String, String> {
    run("yargos-update", &["rollback"]).map(|_| "Went back to the previous version".into()).map_err(|e| clean_log(&e).last().cloned().unwrap_or(e))
}

// ---- songs, system, status ---------------------------------------------------------------------

/// /proc/mounts -> (device, fstype) of the real mount at a path, ignoring the automount stub.
pub fn parse_mount(mounts: &str, path: &str) -> Option<(String, String)> {
    mounts.lines().find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.get(1) == Some(&path) && f.get(2).map(|t| *t != "autofs").unwrap_or(false)).then(|| (f[0].to_string(), f[2].to_string()))
    })
}

/// `df -k PATH` -> (total KiB, free KiB).
pub fn parse_df(out: &str) -> Option<(u64, u64)> {
    let f: Vec<&str> = out.lines().nth(1)?.split_whitespace().collect();
    Some((f.get(1)?.parse().ok()?, f.get(3)?.parse().ok()?))
}

pub fn human(kib: u64) -> String {
    let gb = kib as f64 / 1024.0 / 1024.0;
    if gb >= 10.0 { format!("{gb:.0} GB") } else if gb >= 1.0 { format!("{gb:.1} GB") } else { format!("{} MB", kib / 1024) }
}

/// `song-sources` output (paths under /media/songs or /data/songs) -> the names to show: folder names, "the whole drive",
/// or, for the internal drive, "internal: <folder>".
pub fn parse_sources(out: &str) -> Vec<String> {
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| {
            let l = l.trim_end_matches('/');
            if let Some(name) = l.strip_prefix("/data/songs/") {
                format!("internal: {name}")
            } else {
                match l.strip_prefix("/media/songs/") {
                    Some(name) => name.to_string(),
                    None => "the whole drive".to_string(),
                }
            }
        })
        .collect()
}

pub fn songs_refresh() -> SongsInfo {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    match parse_mount(&mounts, "/media/songs") {
        Some((src, fs)) => {
            let fs = fs.to_uppercase().replace("FUSEBLK", "NTFS");
            let df = run("df", &["-k", "/media/songs"]).ok().and_then(|o| parse_df(&o));
            let label = run("lsblk", &["-no", "LABEL", &src]).map(|o| o.trim().to_string()).unwrap_or_default();
            SongsInfo {
                mounted: true,
                detail: match df {
                    Some((t, _)) => format!("The song drive is connected ({fs}, {}) at /media/songs.", human(t)),
                    None => format!("The song drive is connected ({fs}) at /media/songs."),
                },
                name: if label.is_empty() { "Song drive".into() } else { label },
                space: df.map(|(_, f)| format!("{} free", human(f))).unwrap_or_default(),
                fs,
                sources: run("/usr/lib/yargos/song-sources", &[]).map(|o| parse_sources(&o)).unwrap_or_default(),
                auto: read_auto_songs(),
            }
        }
        None => SongsInfo {
            mounted: false,
            detail: "No song drive found. Plug in a drive labelled YARGSONGS.".into(),
            sources: run("/usr/lib/yargos/song-sources", &[]).map(|o| parse_sources(&o)).unwrap_or_default(),
            auto: read_auto_songs(),
            ..SongsInfo::default()
        },
    }
}

// ---- internal songs (SYSTEM > Storage) ----------------------------------------------------------

static IMPORT_CANCEL: AtomicBool = AtomicBool::new(false);

pub fn import_cancel() {
    IMPORT_CANCEL.store(true, Ordering::Relaxed);
}

/// `yargos-songs list` -> the portable drives that can be imported.
pub fn parse_import_drives(out: &str) -> Vec<ImportDrive> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('|').collect();
            if f.len() < 5 || !f[0].starts_with("/dev/") {
                return None;
            }
            let fs = match f[3] {
                "vfat" => "FAT".to_string(),
                other => other.to_uppercase(),
            };
            Some(ImportDrive { dev: f[0].into(), bytes: f[1].parse().ok()?, label: f[2].trim().into(), fs, uuid: f[4].trim().into() })
        })
        .collect()
}

pub fn import_drives() -> Vec<ImportDrive> {
    run("yargos-songs", &["list"]).map(|o| parse_import_drives(&o)).unwrap_or_default()
}

/// What stays free on the internal drive when songs are copied to it: a tenth of it, between 1.5 and 4 GB. YARG's own
/// files, its updates and the system update download live on the same drive and must always fit.
pub fn reserve_kib(total_kib: u64) -> u64 {
    (total_kib / 10).clamp(1_500_000, 4_000_000)
}

fn data_space() -> (u64, u64) {
    run("df", &["-k", DATA]).ok().and_then(|o| parse_df(&o)).unwrap_or((0, 0))
}

/// The data partition's PARTUUID from the kernel command line (`systemd.mount-extra=PARTUUID=<id>:/data:...`).
pub fn parse_data_partuuid(cmdline: &str) -> Option<String> {
    cmdline.split_whitespace().find_map(|w| {
        let rest = w.strip_prefix("systemd.mount-extra=PARTUUID=")?;
        let (id, tail) = rest.split_once(':')?;
        tail.starts_with("/data:").then(|| id.to_string())
    })
}

/// The device mounted at /data, from /proc/mounts (None if it is not a /dev device or not mounted).
pub fn parse_data_mount_source(mounts: &str) -> Option<String> {
    mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (src, dir) = (f.next()?, f.next()?);
            (dir == "/data" && src.starts_with("/dev/")).then(|| src.to_string())
        })
        .last()
}

/// Sectors left unused after a partition: the disk's size minus where the partition ends.
pub fn slack_sectors(disk: u64, part_start: u64, part_size: u64) -> u64 {
    disk.saturating_sub(part_start + part_size)
}

/// KiB of the drive after the data partition that nothing uses (0 when the partition fills it, or it cannot be told).
pub fn data_slack_kib() -> u64 {
    let slack = || -> Option<u64> {
        // What is mounted at /data is the truth; the boot entry's GUID is only how it got there.
        let dev = match parse_data_mount_source(&std::fs::read_to_string("/proc/mounts").unwrap_or_default()) {
            Some(src) => std::fs::canonicalize(src).ok()?,
            None => {
                let id = parse_data_partuuid(&std::fs::read_to_string("/proc/cmdline").ok()?)?;
                std::fs::canonicalize(format!("/dev/disk/by-partuuid/{id}")).ok()?
            }
        };
        let name = dev.file_name()?.to_str()?.to_string();
        let num = |p: String| std::fs::read_to_string(p).ok()?.trim().parse::<u64>().ok();
        let disk = std::fs::canonicalize(format!("/sys/class/block/{name}/..")).ok()?.file_name()?.to_str()?.to_string();
        Some(slack_sectors(num(format!("/sys/class/block/{disk}/size"))?, num(format!("/sys/class/block/{name}/start"))?, num(format!("/sys/class/block/{name}/size"))?) / 2)
    };
    slack().unwrap_or(0)
}

/// Ask the system to make the data partition fill its drive (what the boot step does; see growdata.sh).
pub fn grow_data() -> Result<String, String> {
    ctl_request_for("grow-data", 120).map_err(|e| format!("Could not use the rest of the drive: {}", e.trim_start_matches("error:").trim()))?;
    Ok("The rest of the drive is now in use".into())
}

/// Does the system run from a disk built into the computer? (Then "Install on this computer's disk" has nothing to do.)
/// Unknown counts as "no": the install row is then shown, which is harmless.
pub fn running_from_internal() -> bool {
    run("yargos-install", &["where"]).map(|o| o.trim() == "internal").unwrap_or(false)
}

/// The venue files on the song drive and how many of them are not in YARG's venue folder yet.
pub fn venues_plan() -> Result<crate::venues::VenuePlan, String> {
    let files = crate::venues::find(std::path::Path::new(crate::venues::DRIVE))?;
    let mut p = crate::venues::plan(&files, std::path::Path::new(crate::venues::DEST));
    let (total, free) = data_space();
    p.free_kib = free;
    p.reserve_kib = reserve_kib(total);
    Ok(p)
}

pub fn venues_add(mut on_progress: impl FnMut(String)) -> Result<String, String> {
    use crate::songcopy::Stop;
    let files = crate::venues::find(std::path::Path::new(crate::venues::DRIVE))?;
    let (total, _) = data_space();
    let reserve = reserve_kib(total);
    let (copied, failed) = crate::venues::copy(&files, std::path::Path::new(crate::venues::DEST), reserve, &|| Some(data_space().1), &mut |d, t| {
        on_progress(format!("Adding venues\u{2026} {}%", (d * 100).checked_div(t).unwrap_or(100)))
    })
    .map_err(|e| match e {
        Stop::Full => "The internal drive is down to the space kept free for the system. Delete some internal songs, then add the venues again.".to_string(),
        Stop::Other(e) => e,
        _ => "Adding the venues stopped".to_string(),
    })?;
    if failed > 0 {
        return Err(format!("{copied} venue file{} added, {failed} could not be copied (was the drive unplugged?)", if copied == 1 { "" } else { "s" }));
    }
    Ok(format!("{copied} venue file{} added. YARG uses them from its next start", if copied == 1 { "" } else { "s" }))
}

pub fn venues_remove() -> Result<String, String> {
    let n = crate::venues::remove_all(std::path::Path::new(crate::venues::DEST))?;
    Ok(format!("{n} venue file{} removed", if n == 1 { "" } else { "s" }))
}

pub fn storage_info() -> StorageInfo {
    let (total, free) = data_space();
    let used = run("du", &["-sk", songcopy::ROOT]).ok().and_then(|o| o.split_whitespace().next().and_then(|n| n.parse().ok())).unwrap_or(0);
    StorageInfo {
        used_kib: used,
        free_kib: free,
        total_kib: total,
        reserve_kib: reserve_kib(total),
        folders: songcopy::list(std::path::Path::new(songcopy::ROOT)).len(),
        slack_kib: data_slack_kib(),
        on_stick: !running_from_internal(),
        venues: crate::venues::installed(std::path::Path::new(crate::venues::DEST)),
    }
}

fn mount_drive(dev: &str) -> Result<(), String> {
    ctl_request_for(&format!("songs-mount {dev}"), 90).map_err(|e| {
        let e = e.trim().trim_start_matches("error:").trim().to_string();
        if e.is_empty() { "Could not open the drive".to_string() } else { e }
    })
}

fn unmount_drive() {
    let _ = ctl_request_for("songs-umount", 20);
}

fn dest_for(drive: &ImportDrive) -> String {
    let root = std::path::Path::new(songcopy::ROOT);
    songcopy::dest_name(&drive.label, &drive.uuid, &|n| songcopy::read_marker(root, n))
}

/// Mount the drive and work out what copying it would do (nothing is copied).
pub fn import_scan(drive: &ImportDrive) -> Result<ImportPlan, songcopy::Stop> {
    use songcopy::Stop;
    IMPORT_CANCEL.store(false, Ordering::Relaxed);
    mount_drive(&drive.dev).map_err(Stop::Other)?;
    let dest = dest_for(drive);
    let plan = songcopy::plan(std::path::Path::new(songcopy::MOUNT), &std::path::Path::new(songcopy::ROOT).join(&dest), &IMPORT_CANCEL);
    unmount_drive();
    let p = plan?;
    if p.files == 0 {
        return Err(Stop::Other(format!("There is nothing to copy on {}: it has no files.", drive.name())));
    }
    let (total, free) = data_space();
    Ok(ImportPlan {
        drive: drive.clone(),
        dest,
        files: p.files,
        bytes: p.bytes,
        todo_files: p.todo_files,
        todo_bytes: p.todo_bytes,
        unreadable: p.unreadable,
        free_kib: free,
        reserve_kib: reserve_kib(total),
    })
}

/// Copy the drive into the internal library. The message is a toast (Ok) or an alert (Err).
pub fn import_run(plan: &ImportPlan, mut on_progress: impl FnMut(String)) -> Result<String, String> {
    use songcopy::Stop;
    IMPORT_CANCEL.store(false, Ordering::Relaxed);
    mount_drive(&plan.drive.dev)?;
    let name = plan.drive.name();
    let dest = std::path::Path::new(songcopy::ROOT).join(&plan.dest);
    let mut last = Instant::now() - Duration::from_secs(1);
    let r = songcopy::run(
        std::path::Path::new(songcopy::MOUNT),
        &dest,
        &plan.drive.uuid,
        plan.todo_bytes,
        plan.reserve_kib,
        &|| Some(data_space().1),
        &IMPORT_CANCEL,
        &mut |done, total| {
            if last.elapsed() >= Duration::from_millis(300) {
                last = Instant::now();
                let pct = if total == 0 { 0 } else { (done * 100 / total).min(100) };
                on_progress(format!("Copying {name}\u{2026} {pct}%  ({} of {})", human_kib(done / 1024), human_kib(total / 1024)));
            }
        },
    );
    unmount_drive();
    let _ = run("sync", &[]);
    match r {
        Ok(rep) if rep.failed_files == 0 => Ok(format!("Copied {} files ({}) from {name}", rep.copied_files, human_kib(rep.copied_bytes / 1024))),
        Ok(rep) => Err(format!(
            "Copied {} files, but {} could not be copied (unreadable, or the drive was disturbed). Import the drive again to retry them.",
            rep.copied_files, rep.failed_files
        )),
        Err(Stop::Cancelled) => Ok("Stopped. What was copied is kept: import the drive again to carry on".into()),
        Err(Stop::Full) => Err("The internal drive is nearly full, so the copy stopped. Delete some songs to make room, then import the drive again to carry on.".into()),
        Err(Stop::Gone) => Err("The drive stopped answering. Was it unplugged? Plug it in and import it again to carry on.".into()),
        Err(Stop::Other(e)) => Err(e),
    }
}

/// The internal songs in a folder; a folder that is gone (just deleted) shows the nearest one above it.
pub fn songs_browse(mut path: Vec<String>) -> Res {
    let root = std::path::Path::new(songcopy::ROOT);
    loop {
        if let Some(dir) = songcopy::library_path(root, &path).filter(|p| p.is_dir()) {
            return Res::Browse { entries: songcopy::list(&dir), path };
        }
        if path.pop().is_none() {
            return Res::Browse { path, entries: vec![] };
        }
    }
}

pub fn songs_delete(path: &[String]) -> Result<String, String> {
    songcopy::remove(std::path::Path::new(songcopy::ROOT), path).map(|_| if path.is_empty() { "All internal songs deleted".to_string() } else { "Deleted".to_string() })
}

pub fn songs_status() -> String {
    // Only /proc/mounts and df: this runs every few seconds while the main menu is up, so it must not walk the drive.
    if parse_mount(&std::fs::read_to_string("/proc/mounts").unwrap_or_default(), "/media/songs").is_some() {
        let free = run("df", &["-k", "/media/songs"]).ok().and_then(|o| parse_df(&o)).map(|(_, f)| format!(", {} free", human(f))).unwrap_or_default();
        format!("connected{free}")
    } else {
        "not connected".into()
    }
}

/// Game controllers (the Wii guitars and drums show up as PlayStation instruments): the same ones the Devices screen lists.
pub fn pad_count() -> usize {
    parse_pads(&std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default()).len()
}

pub fn status(sound_label: &str, upd: &UpdInfo) -> Status {
    let os = os_info_base();
    // One line about updates: a system update waiting for a restart matters most.
    let update = if os.staged.is_some() {
        Some("System update ready: restart to use it".to_string())
    } else if let Some(v) = &os.available {
        Some(format!("System {v} is available"))
    } else if upd.available {
        upd.latest.as_ref().map(|v| format!("YARG {v} is available"))
    } else {
        None
    };
    Status {
        network: net_status(),
        songs: songs_status(),
        sound: sound_label.to_string(),
        yarg: link_target("current").unwrap_or_else(|| "not installed".into()),
        update,
        os_rolled_back: os.rolled_back.clone(),
        pads: pad_count(),
        low_battery: low_battery_lines(),
        os_version: os.running.clone(),
    }
}

// ---- system updates (yargos-os-update, through the root helper) ----------------------------------------------------

/// `key=value` lines (the updater's status file) -> the values by key; a later line wins.
pub fn parse_kv(text: &str) -> std::collections::HashMap<String, String> {
    text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect()
}

pub fn os_info_from(kv: &std::collections::HashMap<String, String>, running: &str, auto: bool) -> OsInfo {
    let get = |k: &str| kv.get(k).filter(|v| !v.is_empty()).cloned();
    OsInfo {
        running: running.to_string(),
        latest: get("latest"),
        available: get("available"),
        staged: get("staged"),
        notes: get("notes").unwrap_or_default(),
        rolled_back: get("rolled_back"),
        previous: get("previous"),
        auto,
        error: get("check_error"),
        why: get("check_why"),
        offline: None,
        offline_hint: None,
        beta: false,
    }
}

/// `yargos-os-update find` output -> (version ready to install, a sentence about something unusable on the drive).
pub fn parse_offline(lines: &[String]) -> (Option<String>, Option<String>) {
    for l in lines {
        let l = l.trim();
        if let Some(v) = l.strip_prefix("offline-old ") {
            return (None, Some(format!("The update on the song drive ({v}) is not newer than this system.")));
        } else if let Some(f) = l.strip_prefix("offline-missing ") {
            return (None, Some(format!("The song drive has the update information but not its image file, {f}. Copy that file next to it.")));
        } else if l == "offline-bad" {
            return (None, Some("The update information on the song drive is not signed by us, so it is ignored.".into()));
        } else if let Some(v) = l.strip_prefix("offline ") {
            return (Some(v.trim().to_string()), None);
        }
    }
    (None, None)
}

/// The updater's state without asking whether the song drive holds an update (cheap: files only).
pub fn os_info_base() -> OsInfo {
    let kv = parse_kv(&std::fs::read_to_string(format!("{DATA}/os-update/status")).unwrap_or_default());
    let running = std::fs::read_to_string("/usr/lib/yargos/version").unwrap_or_default().trim().to_string();
    let auto = std::fs::read_to_string(format!("{DATA}/yargos.conf")).map(|c| !c.lines().any(|l| l.trim() == "OS_AUTO_UPDATE=no")).unwrap_or(true);
    let mut info = os_info_from(&kv, &running, auto);
    info.beta = os_channel_beta();
    info
}

pub fn os_info() -> OsInfo {
    let mut info = os_info_base();
    // Is there an update on the song drive? (only asks while the drive is plugged in)
    if std::path::Path::new("/dev/disk/by-label/YARGSONGS").exists() {
        if let Ok(lines) = os_run("os-find", |_| {}) {
            (info.offline, info.offline_hint) = parse_offline(&lines);
        }
    }
    info
}

// ---- display -----------------------------------------------------------------------------------

/// The screen mode chosen in SYSTEM > Display (`SCREEN_MODE=` in /data/yargos.conf); None: Automatic.
pub fn screen_mode_saved() -> Option<crate::screens::Want> {
    let conf = std::fs::read_to_string(format!("{DATA}/yargos.conf")).ok()?;
    conf.lines().rev().find_map(|l| l.trim().strip_prefix("SCREEN_MODE=")).and_then(crate::screens::Want::parse)
}

pub fn write_screen_mode(want: Option<crate::screens::Want>) -> Result<(), String> {
    match want {
        Some(w) => write_conf_value("SCREEN_MODE", &w.text()),
        None => {
            let path = format!("{DATA}/yargos.conf");
            let old = std::fs::read_to_string(&path).unwrap_or_default();
            let lines: Vec<&str> = old.lines().filter(|l| !l.trim().starts_with("SCREEN_MODE=")).collect();
            std::fs::write(&path, if lines.is_empty() { String::new() } else { lines.join("\n") + "\n" }).map_err(|e| e.to_string())
        }
    }
}

// ---- date and time -----------------------------------------------------------------------------

/// 24-hour clock? `CLOCK24=yes` in /data/yargos.conf (the default is the 12-hour clock with AM/PM).
pub fn clock24() -> bool {
    std::fs::read_to_string(format!("{DATA}/yargos.conf")).map(|c| c.lines().any(|l| l.trim() == "CLOCK24=yes")).unwrap_or(false)
}

pub fn write_clock24(on: bool) -> Result<String, String> {
    write_conf_flag("CLOCK24", on)?;
    Ok(format!("Clock set to {}", if on { "24-hour" } else { "12-hour" }))
}

/// The strftime format of the clock in the corner: "Sun Oct 18  9:41 PM" or "Sun Oct 18  21:41".
pub fn clock_format(use24: bool) -> &'static str {
    if use24 { "+%a %b %-d  %H:%M" } else { "+%a %b %-d  %-I:%M %p" }
}

/// The date and time now in the chosen time zone, as the corner clock shows it (empty if `date` does not answer).
pub fn clock_text() -> String {
    run("date", &[clock_format(clock24())]).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// The time zone the system uses now: /etc/timezone, else where /etc/localtime points.
pub fn tz_current() -> String {
    if let Ok(t) = std::fs::read_to_string("/etc/timezone") {
        if !t.trim().is_empty() {
            return t.trim().to_string();
        }
    }
    std::fs::read_link("/etc/localtime").ok().and_then(|p| p.to_string_lossy().split("zoneinfo/").nth(1).map(String::from)).unwrap_or_else(|| "Etc/UTC".into())
}

/// `zone.tab` ("CC<TAB>coordinates<TAB>Region/City<TAB>comment") -> the zones, by id.
pub fn parse_zone_tab(text: &str) -> Vec<TzEntry> {
    let mut v: Vec<TzEntry> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let id = f.get(2)?.trim();
            let (region, rest) = id.split_once('/')?;
            if region.is_empty() || rest.is_empty() || !valid_zone_id(id) {
                return None;
            }
            Some(TzEntry { id: id.to_string(), place: rest.replace('_', " ").replace('/', " / "), note: f.get(3).map(|c| c.trim().to_string()).unwrap_or_default() })
        })
        .collect();
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v.dedup_by(|a, b| a.id == b.id);
    v
}

/// A time zone name the system helper would accept: letters, digits and _ + - / only, no "..", nothing absolute.
pub fn valid_zone_id(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('/') && !id.contains("..") && id.chars().all(|c| c.is_ascii_alphanumeric() || "_+-/".contains(c))
}

pub fn zone_list() -> Vec<TzEntry> {
    parse_zone_tab(&std::fs::read_to_string("/usr/share/zoneinfo/zone.tab").unwrap_or_default())
}

/// Choose the time zone: kept in /data/yargos.conf (it survives system updates) and applied by the root helper.
pub fn tz_set(id: &str) -> Result<String, String> {
    if !valid_zone_id(id) || !std::path::Path::new("/usr/share/zoneinfo").join(id).is_file() {
        return Err(format!("{id} is not a time zone this system knows"));
    }
    write_conf_value("TIMEZONE", id)?;
    ctl_request("timezone-apply").map_err(|e| format!("Could not set the time zone: {e}"))?;
    Ok(format!("Time zone: {}", id.replace('_', " ")))
}

/// At start-up: the chosen time zone (if any) is applied again, the system folder starts every update with UTC.
pub fn tz_apply_saved() {
    let has = std::fs::read_to_string(format!("{DATA}/yargos.conf")).map(|c| c.lines().any(|l| l.trim().starts_with("TIMEZONE="))).unwrap_or(false);
    if has {
        let _ = ctl_request("timezone-apply");
    }
}

/// Is the clock set from the internet? (`timedatectl show -p NTPSynchronized`)
pub fn ntp_synced() -> Option<bool> {
    run("timedatectl", &["show", "-p", "NTPSynchronized", "--value"]).ok().map(|o| o.trim() == "yes")
}

/// Does this device follow the beta channel (test versions before everyone else)? `OS_CHANNEL=beta` in /data/yargos.conf.
pub fn os_channel_beta() -> bool {
    std::fs::read_to_string(format!("{DATA}/yargos.conf")).map(|c| c.lines().any(|l| l.trim() == "OS_CHANNEL=beta")).unwrap_or(false)
}

pub fn write_os_channel(beta: bool) -> Result<String, String> {
    write_conf_value("OS_CHANNEL", if beta { "beta" } else { "stable" })?;
    Ok(if beta { "Test versions on. Choose Check for a system update".into() } else { "Test versions off: only stable versions from now on".to_string() })
}

pub fn write_auto_os(on: bool) -> Result<String, String> {
    write_conf_flag("OS_AUTO_UPDATE", on)?;
    Ok(format!("Automatic system updates {}", if on { "on" } else { "off" }))
}

/// The last message of a failed system update, in words for the screen.
pub fn os_error(lines: &[String]) -> String {
    if CANCELLED.load(Ordering::Relaxed) {
        return "Update cancelled. Nothing was changed.".into();
    }
    let last = lines.iter().rev().find(|l| !l.starts_with("error:")).cloned().unwrap_or_else(|| "it did not finish".into());
    if last.contains("could not reach") {
        // "could not reach the update server: <why>": the reason stays, with what to do about it.
        let mut c = last.chars();
        let text = c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or(last);
        format!("{text}. Check Wi-Fi and try again.")
    } else {
        let mut c = last.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or(last)
    }
}

/// Ask the root helper to run a system updater command (`os-check`, `os-update`, `os-goback`...). Progress comes back as
/// lines ("Downloading the update… 40%"); Ok holds the messages, Err the reason.
/// A `PROGRESS percent [MB-done MB-total [KB/s]]` line (what follows the word) -> the text on the screen.
pub fn progress_text(phase: &str, fields: &str) -> Option<String> {
    let f: Vec<&str> = fields.split_whitespace().collect();
    let pct: u32 = f.first()?.parse().ok()?;
    let mut text = format!("{phase}\u{2026} {}%", pct.min(100));
    if let (Some(Ok(done)), Some(Ok(total))) = (f.get(1).map(|v| v.parse::<u64>()), f.get(2).map(|v| v.parse::<u64>())) {
        text += &format!("  ({done} of {total} MB");
        if let Some(Ok(kb)) = f.get(3).map(|v| v.parse::<u64>()) {
            text += &if kb >= 1024 { format!(", {:.1} MB/s", kb as f64 / 1024.0) } else if kb < 50 { format!(", only {kb} KB/s: very slow") } else { format!(", {kb} KB/s") };
        }
        text += ")";
    }
    Some(text)
}

/// While any of these exist the automatic Wiimote scan sits out: on many laptops Wi-Fi and Bluetooth share one radio chip and
/// a scan that never stops starves a download (an update crawled at 0%).
static SCAN_PAUSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub struct ScanPause;
impl ScanPause {
    pub fn new() -> Self {
        SCAN_PAUSES.fetch_add(1, Ordering::Relaxed);
        ScanPause
    }
}
impl Drop for ScanPause {
    fn drop(&mut self) {
        SCAN_PAUSES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn os_run(word: &str, mut on_progress: impl FnMut(String)) -> Result<Vec<String>, String> {
    CANCELLED.store(false, Ordering::Relaxed);
    let mut s = std::os::unix::net::UnixStream::connect(CTL_SOCKET).map_err(|e| format!("cannot reach the system helper: {e}"))?;
    s.write_all(format!("{word}\n").as_bytes()).map_err(|e| e.to_string())?;
    let (mut phase, mut text, mut ended_ok) = ("Downloading the update".to_string(), vec![], false);
    for line in std::io::BufReader::new(s).lines().map_while(Result::ok) {
        let t = line.trim().trim_start_matches("yargos-os-update: ").to_string();
        if let Some(text) = t.strip_prefix("PROGRESS ").and_then(|f| progress_text(&phase, f)) {
            on_progress(text);
        } else if let Some(step) = t.strip_prefix("STEP ") {
            phase = match step.trim() {
                "downloading" => "Downloading the update",
                "checking" => "Checking the download",
                "writing" => "Installing the update",
                "verifying" => "Checking the new system",
                _ => "Finishing",
            }
            .to_string();
            on_progress(format!("{phase}\u{2026}"));
        } else if t == "ok" {
            ended_ok = true;
        } else if !t.is_empty() {
            text.push(t);
        }
    }
    if ended_ok { Ok(text) } else { Err(os_error(&text)) }
}

pub fn os_cancel() {
    CANCELLED.store(true, Ordering::Relaxed);
    let _ = ctl_request("os-cancel");
}

pub fn sound_label() -> String {
    let outs = run("aplay", &["-l"]).map(|o| parse_aplay(&o)).unwrap_or_default();
    // A chosen headset: its name while it plays, or a note that it is off (the speakers play meanwhile).
    if let Some(mac) = read_prefer() {
        let name = bt_name(&mac);
        if parse_asound_bt(&std::fs::read_to_string(ASOUND).unwrap_or_default()).as_deref() == Some(mac.as_str()) {
            return format!("Bluetooth: {name}");
        }
        let speakers = best_output(&outs).map(|o| o.label.clone()).unwrap_or_else(|| "no sound device".into());
        return format!("{speakers} ({name} is off)");
    }
    match saved_output(&outs).and_then(|(c, d)| outs.iter().find(|o| o.card == c && o.dev == d)).or_else(|| best_output(&outs)) {
        Some(o) => o.label.clone(),
        None => "no sound device".into(),
    }
}

pub fn sys_info() -> Vec<String> {
    let kernel = run("uname", &["-r"]).unwrap_or_default().trim().to_string();
    let up = std::fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok())).unwrap_or(0.0) as u64;
    let mem = std::fs::read_to_string("/proc/meminfo").ok().map(|s| {
        let get = |k: &str| s.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        (get("MemTotal:") - get("MemAvailable:"), get("MemTotal:"))
    });
    let mut v = vec![format!("YARGOS (Linux {kernel})"), format!("Up for {} min", up / 60)];
    if let Some((used, total)) = mem {
        v.push(format!("Memory: {} used of {}", human(used), human(total)));
    }
    if let Some((t, f)) = run("df", &["-k", DATA]).ok().and_then(|o| parse_df(&o)) {
        v.push(format!("Data disk: {} free of {}", human(f), human(t)));
    }
    v
}

/// One request to the root helper (see ctl.rs); Ok if it answered "ok".
fn ctl_request(line: &str) -> Result<(), String> {
    ctl_request_for(line, 5)
}

/// Like `ctl_request`, for a request that may take longer than a few seconds to answer (mounting a big drive).
fn ctl_request_for(line: &str, secs: u64) -> Result<(), String> {
    let mut s = std::os::unix::net::UnixStream::connect(CTL_SOCKET).map_err(|e| format!("cannot reach the system helper: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(secs))).ok();
    s.write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    if reply.starts_with("ok") { Ok(()) } else { Err(reply.trim().to_string()) }
}

pub fn power(p: Power) -> Result<(), String> {
    ctl_request(if p == Power::Shutdown { "poweroff" } else { "reboot" })
}

// ---- connected devices ---------------------------------------------------------------------------

/// `/proc/asound/seq/clients` -> (client name, its port names) for real MIDI clients, i.e. not the sequencer's own
/// "System" and "Midi Through".
pub fn parse_seq_clients(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, Vec<String>)> = vec![];
    let mut skip = false;
    for line in text.lines() {
        let t = line.trim();
        let quoted = |s: &str| s.split('"').nth(1).map(str::to_string);
        if t.starts_with("Client") {
            let name = quoted(t).unwrap_or_default();
            skip = name.is_empty() || name == "System" || name == "Midi Through";
            if !skip {
                out.push((name, vec![]));
            }
        } else if t.starts_with("Port") && !skip {
            if let (Some(p), Some(last)) = (quoted(t), out.last_mut()) {
                last.1.push(p);
            }
        }
    }
    out.into_iter().map(|(n, p)| (n, p.join(", "))).collect()
}

/// `/proc/asound/cards` -> card names ("HDA Intel", "Logitech USB Microphone").
pub fn parse_cards(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| l.contains('[') && l.contains("]:"))
        .filter_map(|l| l.split("]:").nth(1))
        .filter_map(|r| r.split(" - ").nth(1))
        .map(|n| n.trim().to_string())
        .collect()
}

/// `/proc/bus/input/devices` -> names of devices that are game controllers (they have a js handler).
pub fn parse_pads(text: &str) -> Vec<String> {
    text.split("\n\n")
        .filter(|b| b.lines().any(|l| l.starts_with("H:") && l.trim_start_matches("H:").trim().trim_start_matches("Handlers=").split_whitespace().any(|w| w.starts_with("js"))))
        .filter_map(|b| b.lines().find(|l| l.starts_with("N:")).and_then(|l| l.split('"').nth(1)).map(str::to_string))
        .collect()
}

/// `/proc/bus/input/devices` -> names of keyboards that are not USB ones (laptop keyboard, Bluetooth keyboards; USB
/// ones are listed with their USB device). A real keyboard handles key auto-repeat (EV bit 20); power buttons do not.
pub fn parse_keyboards(text: &str) -> Vec<String> {
    text.split("\n\n")
        .filter(|b| {
            let has = |p: &str| b.lines().any(|l| l.starts_with(p));
            let usb = b.lines().any(|l| l.starts_with("I:") && l.contains("Bus=0003"));
            let kbd = b.lines().any(|l| l.starts_with("H:") && l.split_whitespace().any(|w| w == "kbd"));
            let rep = b.lines().find_map(|l| l.strip_prefix("B: EV=")).and_then(|h| u64::from_str_radix(h.trim(), 16).ok()).is_some_and(|ev| ev & (1 << 20) != 0);
            has("N:") && kbd && rep && !usb
        })
        .filter_map(|b| b.lines().find(|l| l.starts_with("N:")).and_then(|l| l.split('"').nth(1)).map(str::to_string))
        .collect()
}

/// What a USB device says it is, from its HID interfaces: boot protocol 1 = keyboard, 2 = mouse. The second value is
/// whether the kernel made an input device for it (if not, the device is there but nothing it sends reaches YARG).
fn usb_input_kind(dev: &std::path::Path) -> Option<(&'static str, bool)> {
    let name = dev.file_name()?.to_string_lossy().to_string();
    let mut ifaces: Vec<(&'static str, bool)> = vec![];
    for e in std::fs::read_dir(dev).ok()?.filter_map(|e| e.ok()) {
        let n = e.file_name().to_string_lossy().to_string();
        if !n.starts_with(&format!("{name}:")) || sysfs(&e.path(), "bInterfaceClass") != "03" {
            continue;
        }
        let kind = match sysfs(&e.path(), "bInterfaceProtocol").as_str() {
            "01" => "KEYBOARD",
            "02" => "MOUSE",
            _ => continue,
        };
        // interface -> HID device (0003:VVVV:PPPP.000N) -> input/inputN
        let has_input = std::fs::read_dir(e.path()).map(|d| d.filter_map(|x| x.ok()).any(|h| h.path().join("input").is_dir())).unwrap_or(false);
        ifaces.push((kind, has_input));
    }
    // A receiver with a keyboard and a mouse interface is a keyboard.
    let kind = if ifaces.iter().any(|i| i.0 == "KEYBOARD") { "KEYBOARD" } else { ifaces.first()?.0 };
    Some((kind, ifaces.iter().any(|i| i.0 == kind && i.1)))
}

/// Did the kernel turn this USB device into something that has its own row (a sound card, a game pad, a keyboard)?
/// Those rows say it better than the raw USB one, which is only shown for a device that became nothing.
fn usb_has_function(dev: &std::path::Path) -> bool {
    let name = dev.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let Ok(dir) = std::fs::read_dir(dev) else { return false };
    dir.filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with(&format!("{name}:"))).any(|e| {
        let driver = std::fs::read_link(e.path().join("driver")).ok().and_then(|d| d.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default();
        match driver.as_str() {
            "snd-usb-audio" | "xpad" => true,
            "usbhid" => std::fs::read_dir(e.path()).map(|d| d.filter_map(|x| x.ok()).any(|h| h.path().join("input").is_dir())).unwrap_or(false),
            _ => false,
        }
    })
}

fn sysfs(dir: &std::path::Path, f: &str) -> String {
    std::fs::read_to_string(dir.join(f)).map(|s| s.trim().to_string()).unwrap_or_default()
}

pub fn devices_list() -> Vec<DeviceEntry> {
    let mut v = vec![];
    if let Ok(dir) = std::fs::read_dir("/sys/bus/usb/devices") {
        let mut usb: Vec<DeviceEntry> = dir
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                !n.contains(':') && !n.starts_with("usb") // devices only: not interfaces, not root hubs
            })
            .filter(|e| sysfs(&e.path(), "bDeviceClass") != "09") // not hubs
            .flat_map(|e| {
                let p = e.path();
                let (vid, pid) = (sysfs(&p, "idVendor"), sysfs(&p, "idProduct"));
                let (prod, man) = (sysfs(&p, "product"), sysfs(&p, "manufacturer"));
                let name = if !prod.is_empty() { prod } else if !man.is_empty() { man.clone() } else { format!("USB device {vid}:{pid}") };
                let id = format!("{vid}:{pid}");
                match usb_input_kind(&p) {
                    Some((kind, true)) => vec![DeviceEntry { kind, name, detail: id }],
                    // Recognised as a keyboard or mouse but the kernel made no input device: say so, and keep the USB id.
                    Some((kind, false)) => vec![DeviceEntry { kind, name: name.clone(), detail: "NO INPUT".into() }, DeviceEntry { kind: "USB", name, detail: id }],
                    None if usb_has_function(&p) => vec![],
                    None => vec![DeviceEntry { kind: "USB", name, detail: id }],
                }
            })
            .collect();
        usb.sort_by(|a, b| a.name.cmp(&b.name));
        v.extend(usb);
    }
    for (name, ports) in parse_seq_clients(&std::fs::read_to_string("/proc/asound/seq/clients").unwrap_or_default()) {
        v.push(DeviceEntry { kind: "MIDI", name, detail: ports });
    }
    for name in parse_cards(&std::fs::read_to_string("/proc/asound/cards").unwrap_or_default()) {
        v.push(DeviceEntry { kind: "SOUND", name, detail: String::new() });
    }
    let input = std::fs::read_to_string("/proc/bus/input/devices").unwrap_or_default();
    for name in parse_keyboards(&input) {
        v.push(DeviceEntry { kind: "KEYBOARD", name, detail: String::new() });
    }
    for name in parse_pads(&input) {
        // The bridges present Wii guitars and Xbox drums as PlayStation instruments: that is the one YARG lists.
        let detail = if name.contains("PlayStation") { "what YARG sees".into() } else { String::new() };
        v.push(DeviceEntry { kind: "PAD", name, detail });
    }
    v
}

// ---- installing to a disk --------------------------------------------------------------------

/// `yargos-install list` output: `/dev/NAME|bytes|model|transport|removable` per line.
pub fn parse_disks(out: &str) -> Vec<Disk> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.trim().split('|').collect();
            if f.len() < 5 || !f[0].starts_with("/dev/") {
                return None;
            }
            Some(Disk { path: f[0].to_string(), bytes: f[1].parse().ok()?, model: f[2].to_string(), removable: f[3] == "usb" || f[4] == "1" })
        })
        .collect()
}

pub fn install_disks() -> Vec<Disk> {
    run("yargos-install", &["list"]).map(|o| parse_disks(&o)).unwrap_or_default()
}

/// Was the boot menu's "Install" entry chosen?
pub fn install_requested() -> bool {
    std::fs::read_to_string("/proc/cmdline").map(|c| c.split_whitespace().any(|w| w == "yargos.install=1")).unwrap_or(false)
}

#[derive(Debug, PartialEq)]
pub enum InstallLine {
    Step(String),
    Done,
    Error(String),
    Other,
}

/// One line of the installer's output: `STEP 3/6 Copying the system`, `DONE` or `ERROR text`.
pub fn parse_install_line(line: &str) -> InstallLine {
    let line = line.trim();
    if line == "DONE" {
        InstallLine::Done
    } else if let Some(e) = line.strip_prefix("ERROR ") {
        InstallLine::Error(e.to_string())
    } else if let Some(rest) = line.strip_prefix("STEP ") {
        match rest.split_once(' ') {
            Some((n, text)) => InstallLine::Step(format!("{text} (step {})", n.replace('/', " of "))),
            None => InstallLine::Other,
        }
    } else {
        InstallLine::Other
    }
}

/// Ask the root helper to erase `disk` and install on it, reporting each step as it happens.
pub fn install_run(disk: &str, mut on_step: impl FnMut(String)) -> Result<(), String> {
    let mut s = std::os::unix::net::UnixStream::connect(CTL_SOCKET).map_err(|e| format!("cannot reach the system helper: {e}"))?;
    s.write_all(format!("install {disk}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut finished = None;
    for line in std::io::BufReader::new(s).lines() {
        let Ok(line) = line else { break };
        match parse_install_line(&line) {
            InstallLine::Step(t) => on_step(t),
            InstallLine::Done => finished = Some(Ok(())),
            InstallLine::Error(e) => finished = Some(Err(e)),
            InstallLine::Other => {}
        }
    }
    finished.unwrap_or_else(|| Err("The installer stopped without finishing".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NETS: &str = "\x1b[1m                               Available networks\x1b[0m\n\
--------------------------------------------------------------------------------\n\
\x1b[1;90m      Network name                    Security  Signal\x1b[0m\n\
--------------------------------------------------------------------------------\n\
\x1b[1;90m  >   \x1b[0mLiving Room                     psk       \x1b[1;90m****\x1b[0m\n\
      Neighbour 5G                    psk       ***\n\
      Cafe Guest                      open      **\n";

    #[test]
    fn parses_iwctl_networks_with_colour_codes_and_spaces_in_names() {
        let nets = parse_networks(NETS, &["Living Room".to_string()]);
        assert_eq!(nets.len(), 3);
        assert_eq!(nets[0], Network { name: "Living Room".into(), secured: true, signal: 4, connected: true, known: true });
        assert_eq!(nets[1].name, "Neighbour 5G");
        assert!(!nets[1].known && nets[1].secured && nets[1].signal == 3);
        assert!(!nets[2].secured && nets[2].signal == 2);
    }

    #[test]
    fn parses_known_networks() {
        let out = "                                Known Networks\n-----\n    Name                              Security  Hidden    Last connected\n-----\n    Living Room                       psk       No        Oct 08, 12:00\n    Cafe Guest                        open      No        Oct 01, 09:30\n";
        assert_eq!(parse_known(out), vec!["Living Room", "Cafe Guest"]);
    }

    #[test]
    fn parses_ip_addr_and_connected_ssid() {
        let out = "2: enp0s1    inet 10.0.2.15/24 brd 10.0.2.255 scope global dynamic enp0s1\n3: wlan0    inet 192.168.1.42/24 brd 192.168.1.255 scope global wlan0\n";
        assert_eq!(parse_ip_addr(out), vec![("enp0s1".into(), "10.0.2.15".into()), ("wlan0".into(), "192.168.1.42".into())]);
        let show = "                           Station: wlan0\n  State                connected\n  Connected network    Living Room\n  IPv4 address         192.168.1.42\n";
        assert_eq!(parse_connected_ssid(show).as_deref(), Some("Living Room"));
    }

    #[test]
    fn keyboards_are_found_by_key_repeat_and_usb_ones_are_left_to_the_usb_list() {
        let input = "I: Bus=0011 Vendor=0001 Product=0001 Version=ab41\nN: Name=\"AT Translated Set 2 keyboard\"\nH: Handlers=sysrq kbd event1 leds\nB: EV=120013\n\n\
I: Bus=0019 Vendor=0000 Product=0001 Version=0000\nN: Name=\"Power Button\"\nH: Handlers=kbd event0\nB: EV=3\n\n\
I: Bus=0003 Vendor=1a81 Product=1004 Version=0110\nN: Name=\"Rii Keyboard\"\nH: Handlers=sysrq kbd event5 leds\nB: EV=120013\n\n\
I: Bus=0005 Vendor=046d Product=b34e Version=0001\nN: Name=\"BT Keys\"\nH: Handlers=sysrq kbd event6 leds\nB: EV=120013\n";
        assert_eq!(parse_keyboards(input), vec!["AT Translated Set 2 keyboard", "BT Keys"]);
    }

    #[test]
    fn scan_output_gives_the_wiimotes_that_answered() {
        let known = vec![("00:1E:35:AA:00:01".to_string(), "Nintendo RVL-CNT-01".to_string()), ("11:22:33:44:55:66".to_string(), "Some Speaker".to_string())];
        let scan = "Discovery started\n[\x1b[0;92mCHG\x1b[0m] Controller 8C:B8 Discovering: yes\n\
[bluetooth]# [CHG] Device 00:1E:35:AA:00:01 RSSI: 0xffffffc8 (-56)\n\
[NEW] Device 00:1E:35:BB:00:02 00-1E-35-BB-00-02\n\
[CHG] Device 00:1E:35:BB:00:02 Name: Nintendo RVL-CNT-01-TR\n\
[CHG] Device 11:22:33:44:55:66 RSSI: 0xffffffc8 (-56)\n\
[NEW] Device 77:77:77:77:77:77 Nintendo RVL-WBC-01\n[DEL] Device 00:1E:35:CC:00:03 Nintendo RVL-CNT-01\n";
        assert_eq!(parse_scan_wiimotes(scan, &known), vec!["00:1E:35:AA:00:01", "00:1E:35:BB:00:02"]);
        assert!(parse_scan_wiimotes("Discovery started\n", &known).is_empty());
    }

    #[test]
    fn the_updater_status_file_becomes_what_the_screen_shows() {
        let kv = parse_kv("running=1\nlatest=3\navailable=3\nnotes=Faster \nstaged=\ncheck_error=offline\nrolled_back=2\nprevious=0\n");
        let o = os_info_from(&kv, "1", true);
        assert_eq!((o.available.as_deref(), o.staged.as_deref(), o.rolled_back.as_deref(), o.previous.as_deref()), (Some("3"), None, Some("2"), Some("0")));
        assert_eq!(o.notes, "Faster");
        assert_eq!(o.error.as_deref(), Some("offline"));
        assert!(os_info_from(&parse_kv(""), "1", false).latest.is_none());
    }

    #[test]
    fn system_update_errors_are_put_in_words() {
        let e = os_error(&["could not reach the update server: the connection was cut off".to_string(), "error: x".to_string()]);
        assert!(e.contains("Wi-Fi") && e.contains("the connection was cut off"), "{e}");
        assert_eq!(
            os_error(&["the download failed at 41% after 6 tries: the connection timed out or stalled".to_string()]),
            "The download failed at 41% after 6 tries: the connection timed out or stalled"
        );
        assert_eq!(os_error(&["the download is damaged (checksum); not installing".to_string(), "error: the system update did not finish".to_string()]), "The download is damaged (checksum); not installing");
    }

    #[test]
    fn what_is_on_the_song_drive_is_told_from_the_finder_output() {
        let l = |s: &str| vec![s.to_string()];
        assert_eq!(parse_offline(&l("offline 2026.11.1")), (Some("2026.11.1".into()), None));
        assert!(parse_offline(&l("offline-old 2026.10.13")).1.unwrap().contains("not newer"));
        assert!(parse_offline(&l("offline-missing rootfs-2026.11.1.img.xz")).1.unwrap().contains("rootfs-2026.11.1.img.xz"));
        assert!(parse_offline(&l("offline-bad")).1.unwrap().contains("not signed"));
        assert_eq!(parse_offline(&[]), (None, None));
        // Other lines in the output (log lines) do not matter.
        assert_eq!(parse_offline(&["yargos-os-update: x".to_string(), "offline 3".to_string()]).0.as_deref(), Some("3"));
    }

    #[test]
    fn update_output_lines_are_told_apart() {
        assert_eq!(parse_update_line("yargos-update: PROGRESS 42"), UpdLine::Progress(42));
        assert_eq!(parse_update_line("yargos-update: PROGRESS 250"), UpdLine::Progress(100));
        assert_eq!(parse_update_line("yargos-update: UNPACK 64"), UpdLine::Unpack(64));
        assert_eq!(parse_update_line("yargos-update: STEP unpacking"), UpdLine::Step("unpacking".into()));
        assert_eq!(parse_update_line("yargos-update: downloading 0.15.0"), UpdLine::Text("downloading 0.15.0".into()));
        assert!(update_error(&["could not read the latest release (offline?)".to_string()]).contains("Wi-Fi"));
        assert_eq!(update_error(&["checksum mismatch".to_string()]), "checksum mismatch");
    }

    #[test]
    fn hdmi_ports_say_whether_a_screen_is_plugged_in() {
        let eld_tv = "monitor_present\t\t1\neld_valid\t\t1\nmonitor_name\t\tLG TV\n";
        let eld_none = "monitor_present\t\t0\neld_valid\t\t0\n";
        assert_eq!(parse_eld(eld_tv), Some("LG TV".into()));
        assert_eq!(parse_eld(eld_none), None);
        assert_eq!(parse_eld("monitor_present\t\t1\neld_valid\t\t1\n"), Some(String::new()));
        assert_eq!(parse_eld("monitor_present\t\t1\neld_valid\t\t0\n"), None);
        assert_eq!(hdmi_port("HDMI 2 (HD-Audio Generic)"), Some(2));
        assert_eq!(hdmi_port("Generic Analog (HD-Audio Generic)"), None);
        let out = "card 0: Generic [HD-Audio Generic], device 3: HDMI 0 * [HDMI 0 *]\ncard 0: Generic [HD-Audio Generic], device 7: HDMI 1 [HDMI 1]\ncard 1: Generic_1 [HD-Audio Generic], device 0: ALC285 Analog [ALC285 Analog]\n";
        let mut outs = parse_aplay(out);
        assert_eq!(outs[0].label, "HDMI 0 (HD-Audio Generic)");   // (the kernel's " *" is not shown)
        mark_screens(&mut outs, &|card, port| (card == 0).then(|| if port == 1 { eld_tv.to_string() } else { eld_none.to_string() }));
        assert_eq!(outs[0].label, "HDMI 0 (HD-Audio Generic) - nothing connected");
        assert_eq!(outs[1].label, "HDMI 1 (HD-Audio Generic) - LG TV connected");
        assert_eq!(outs[2].label, "ALC285 Analog (HD-Audio Generic)");   // (not a screen: unchanged)
        // with no ELD file at all the name stays as it was
        let mut outs = parse_aplay(out);
        mark_screens(&mut outs, &|_, _| None);
        assert_eq!(outs[1].label, "HDMI 1 (HD-Audio Generic)");
        // best_output still avoids screens
        assert_eq!(best_output(&outs).map(|o| o.dev), Some(0));
    }

    #[test]
    fn download_progress_shows_size_and_speed() {
        assert_eq!(progress_text("Downloading", "7").as_deref(), Some("Downloading\u{2026} 7%"));
        assert_eq!(progress_text("Downloading", "7 12 158").as_deref(), Some("Downloading\u{2026} 7%  (12 of 158 MB)"));
        assert_eq!(progress_text("Downloading", "7 12 158 850").as_deref(), Some("Downloading\u{2026} 7%  (12 of 158 MB, 850 KB/s)"));
        assert_eq!(progress_text("Downloading", "0 0 158 4").as_deref(), Some("Downloading\u{2026} 0%  (0 of 158 MB, only 4 KB/s: very slow)"));
        assert_eq!(progress_text("Downloading", "50 79 158 2560").as_deref(), Some("Downloading\u{2026} 50%  (79 of 158 MB, 2.5 MB/s)"));
        assert_eq!(progress_text("Downloading", "x"), None);
        assert_eq!(progress_text("Downloading", "").as_deref(), None);
    }

    #[test]
    fn the_wiimote_scan_sits_out_while_a_download_runs() {
        assert_eq!(SCAN_PAUSES.load(Ordering::Relaxed), 0);
        let a = ScanPause::new();
        let b = ScanPause::new();
        assert!(matches!(wii_auto_step(), WiiAuto::Nothing));
        drop(a);
        assert_eq!(SCAN_PAUSES.load(Ordering::Relaxed), 1);
        drop(b);
        assert_eq!(SCAN_PAUSES.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_wifi_adapter_power_is_read_from_iwctl() {
        let on = "\x1b[1;90m                                  Device: wlan0\x1b[0m\n  Name                wlan0\n         *  Powered               on                                               \n  Adapter             phy0\n";
        let off = "  Name                wlan0\n         *  Powered               off\n";
        assert_eq!(parse_powered(on), Some(true));
        assert_eq!(parse_powered(off), Some(false));
        assert_eq!(parse_powered("no such device"), None);
    }

    #[test]
    fn time_zones_come_from_zone_tab_and_are_checked() {
        let tab = "# comment\nUS\t+404251-0740023\tAmerica/New_York\tEastern (most areas)\nUS\t+415100-0873900\tAmerica/Chicago\tCentral (most areas)\nAR\t-3436-05827\tAmerica/Argentina/Buenos_Aires\tBuenos Aires (BA, CF)\nJP\t+353916+1394441\tAsia/Tokyo\t\nXX\t+0000+0000\tbad zone\nZZ\t+0\t../etc/passwd\tx\n";
        let z = parse_zone_tab(tab);
        let ids: Vec<&str> = z.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["America/Argentina/Buenos_Aires", "America/Chicago", "America/New_York", "Asia/Tokyo"]);
        assert_eq!(z[2].place, "New York");
        assert_eq!(z[2].note, "Eastern (most areas)");
        assert_eq!(z[0].place, "Argentina / Buenos Aires");
        assert!(valid_zone_id("America/New_York") && valid_zone_id("Etc/GMT+5"));
        for bad in ["", "/etc/passwd", "../x", "a/../b", "America/New York", "a;b", "a\nb"] {
            assert!(!valid_zone_id(bad), "{bad:?}");
        }
        assert_eq!(clock_format(false), "+%a %b %-d  %-I:%M %p");
        assert_eq!(clock_format(true), "+%a %b %-d  %H:%M");
    }

    #[test]
    fn parses_aplay_and_asound() {
        let out = "**** List of PLAYBACK Hardware Devices ****\ncard 0: PCH [HDA Intel PCH], device 0: ALC283 Analog [ALC283 Analog]\n  Subdevices: 1/1\ncard 0: PCH [HDA Intel PCH], device 3: HDMI 0 [HDMI 0]\ncard 1: Audio [USB Audio], device 0: USB Audio [USB Audio]\n";
        let outs = parse_aplay(out);
        assert_eq!(outs.len(), 3);
        assert_eq!(outs[1], Output { card: 0, dev: 3, label: "HDMI 0 (HDA Intel PCH)".into(), bt: None });
        assert_eq!(outs[2].card, 1);
        let cards = parse_card_ids(" 0 [Generic        ]: HDA-Intel - HDA ATI HDMI\n                      HDA ATI HDMI at 0xfd7e8000\n 1 [Audio          ]: USB-Audio - USB Audio\n");
        assert_eq!(cards, vec![(0, "Generic".to_string()), (1, "Audio".to_string())]);
        // The id keeps pointing at the same card when the numbers move; an old numeric file still reads; a missing card is None.
        let conf = asound_text(Some("Audio"), 1, 0);
        assert!(conf.contains("hw:CARD=Audio,DEV=0") && conf.contains("card Audio"));
        assert_eq!(parse_asound(&conf, &cards), Some((1, 0)));
        let moved = vec![(0, "Audio".to_string())];
        assert_eq!(parse_asound(&conf, &moved), Some((0, 0)));
        assert_eq!(parse_asound(&conf, &[]), None);
        assert_eq!(parse_asound(&asound_text(None, 0, 3), &cards), Some((0, 3)));
        assert_eq!(parse_asound("# nothing here", &cards), None);
    }

    #[test]
    fn same_named_devices_are_tagged_with_their_address() {
        let d = |mac: &str, name: &str| BtDevice { mac: mac.into(), name: name.into(), paired: true, connected: false, ready: true, battery: None, battery_low: false, audio: false };
        let mut a = vec![d("00:22:D7:AD:BE:D4", "Nintendo RVL-CNT-01"), d("11:11:11:11:11:11", "Speaker"), d("00:1e:35:00:00:01", "Nintendo RVL-CNT-01"), d("22:22:22:22:22:22", "Pad"), d("33:33:33:33:33:33", "Pad")];
        tag_duplicates(&mut a);
        assert_eq!(a[0].name, "Nintendo RVL-CNT-01 (D4)");
        assert_eq!(a[2].name, "Nintendo RVL-CNT-01 (01)");
        assert_eq!(a[1].name, "Speaker");
        assert_eq!((a[3].name.as_str(), a[4].name.as_str()), ("Pad (22)", "Pad (33)"));
        assert!(a[0].is_wiimote());
        // One guitar alone is tagged too, so its name does not change when a second one turns up.
        let mut one = vec![d("00:22:D7:AD:BE:D4", "Nintendo RVL-CNT-01")];
        tag_duplicates(&mut one);
        assert_eq!(one[0].name, "Nintendo RVL-CNT-01 (D4)");
        // Equal endings: more of the address is used.
        let mut two = vec![d("00:22:D7:AA:BE:D4", "Nintendo RVL-CNT-01"), d("00:22:D7:BB:BE:D4", "Nintendo RVL-CNT-01")];
        tag_duplicates(&mut two);
        assert_eq!((two[0].name.as_str(), two[1].name.as_str()), ("Nintendo RVL-CNT-01 (AA:BE:D4)", "Nintendo RVL-CNT-01 (BB:BE:D4)"));
    }

    #[test]
    fn portable_drives_are_read_from_the_script_output() {
        let out = "/dev/sda1|1000200000000|My Songs|exfat|1234-ABCD\n/dev/sdb|64000000000||vfat|9999-9999\n/dev/sdc1|5|X|ntfs|\nnot a drive\n/dev/sdd1|abc|X|ext4|u\n";
        let d = parse_import_drives(out);
        assert_eq!(d.len(), 3);
        assert_eq!((d[0].dev.as_str(), d[0].label.as_str(), d[0].fs.as_str(), d[0].bytes), ("/dev/sda1", "My Songs", "EXFAT", 1_000_200_000_000));
        assert_eq!((d[1].fs.as_str(), d[1].name()), ("FAT", "USB drive".to_string()));
        assert_eq!(d[2].uuid, "");
    }

    #[test]
    fn a_low_guitar_is_announced_once_until_its_batteries_are_changed() {
        let b = |p: u8, low: bool| WiiBattery { percent: p, low };
        let mut memory = std::collections::HashMap::new();
        let a = "00:22:d7:ad:be:d4".to_string();
        let c = "00:1e:35:00:00:3a".to_string();
        assert!(newly_low(&mut memory, &[(a.clone(), b(80, false)), (c.clone(), b(70, false))]).is_empty());
        let first = newly_low(&mut memory, &[(a.clone(), b(12, true)), (c.clone(), b(69, false))]);
        assert_eq!(first, vec!["Wii guitar (D4) 12%".to_string()]);
        assert!(newly_low(&mut memory, &[(a.clone(), b(11, true)), (c.clone(), b(69, false))]).is_empty(), "not again while it stays low");
        // A bit of recovery under load (to 20%) is not new batteries.
        assert!(newly_low(&mut memory, &[(a.clone(), b(20, false)), (c.clone(), b(69, false))]).is_empty());
        assert!(newly_low(&mut memory, &[(a.clone(), b(14, false)), (c.clone(), b(69, false))]).is_empty());
        // Fresh batteries, then low again later: announced again. The other guitar is told apart.
        assert!(newly_low(&mut memory, &[(a.clone(), b(95, false)), (c.clone(), b(69, false))]).is_empty());
        assert_eq!(newly_low(&mut memory, &[(a.clone(), b(10, true)), (c.clone(), b(5, true))]).len(), 2);
        // A guitar that went away is forgotten.
        newly_low(&mut memory, &[(c.clone(), b(5, true))]);
        assert_eq!(memory.len(), 1);
    }

    #[test]
    fn the_bridges_battery_file_is_read_and_low_is_told() {
        assert_eq!(parse_battery("82 0\n"), Some(WiiBattery { percent: 82, low: false }));
        assert_eq!(parse_battery("12 1"), Some(WiiBattery { percent: 12, low: true }));
        assert_eq!(parse_battery("101 0"), None);
        assert_eq!(parse_battery("50"), None);
        assert_eq!(parse_battery("50 2"), None);
        assert_eq!(parse_battery("abc 0"), None);
        assert_eq!(parse_battery(""), None);
        assert!(!WiiBattery { percent: 82, low: false }.is_low());
        assert!(WiiBattery { percent: 15, low: false }.is_low(), "a low level counts even without the flag");
        assert!(WiiBattery { percent: 60, low: true }.is_low(), "the Wiimote's own flag counts at any level");
        assert_eq!(guitar_label("00:22:d7:ad:be:d4"), "Wii guitar (D4)");
    }

    #[test]
    fn a_network_really_called_unknown_network_keeps_its_name() {
        // (somebody's Wi-Fi is named exactly that: never treat the text as "no name")
        let out = "                       Station: wlan0\n  Scanning              no\n  State                 connected\n  Connected network     unknown network\n  IPv4 address          192.168.0.30\n";
        assert_eq!(parse_connected_ssid(out).as_deref(), Some("unknown network"));
    }

    fn out(card: u32, label: &str) -> Output {
        Output { card, dev: 0, label: label.into(), bt: None }
    }

    #[test]
    fn what_plays_before_yarg_starts_always_exists() {
        let hdmi = out(0, "HDMI 0 (HDA ATI HDMI)");
        let analog = out(1, "ALC285 Analog (HD-Audio Generic)");
        let outs = vec![hdmi.clone(), analog.clone()];
        let mac = "08:DF:1F:AA:BB:CC".to_string();
        let on = vec![mac.clone()];
        // No headset chosen: a good saved card stays, a missing one becomes the speakers.
        assert_eq!(plan_sound(Some((1, 0)), None, None, &[], &outs), SoundPlan::Keep);
        assert_eq!(plan_sound(None, None, None, &[], &outs), SoundPlan::Speakers { card: 1, dev: 0, keep_bt: false });
        // Chosen and connected: it plays on the headset (written once, then kept).
        assert_eq!(plan_sound(Some((1, 0)), None, Some(&mac), &on, &outs), SoundPlan::Bt(mac.clone()));
        assert_eq!(plan_sound(None, Some(&mac), Some(&mac), &on, &outs), SoundPlan::Keep);
        assert_eq!(plan_sound(None, Some("08:df:1f:aa:bb:cc"), Some(&mac), &on, &outs), SoundPlan::Keep, "letter case does not matter");
        // Chosen but switched off: YARG must not be left with an output that does not exist. The speakers play and the choice
        // is kept for the next time it is on.
        assert_eq!(plan_sound(None, Some(&mac), Some(&mac), &[], &outs), SoundPlan::Speakers { card: 1, dev: 0, keep_bt: true });
        assert_eq!(plan_sound(Some((1, 0)), None, Some(&mac), &[], &outs), SoundPlan::Keep);
        // A headset in the config with nothing chosen (a stale file): back to the speakers for good.
        assert_eq!(plan_sound(None, Some(&mac), None, &on, &outs), SoundPlan::Speakers { card: 1, dev: 0, keep_bt: false });
        // No sound card at all: nothing to write.
        assert_eq!(plan_sound(None, None, None, &[], &[]), SoundPlan::Nothing);
    }

    #[test]
    fn the_bluetooth_output_config_is_read_back_and_nothing_else_looks_like_one() {
        let c = asound_text_bt("08:DF:1F:AA:BB:CC");
        assert!(c.contains("type bluealsa") && c.contains("profile \"a2dp\"") && c.contains("pcm.!default"));
        assert!(c.contains("rate 44100") && c.contains("channels 2") && c.contains("format S16_LE"), "the slave is pinned");
        assert_eq!(parse_asound_bt(&c).as_deref(), Some("08:DF:1F:AA:BB:CC"));
        let hw = asound_text(Some("Audio"), 1, 0);
        assert_eq!(parse_asound_bt(&hw), None);
        assert_eq!(parse_asound(&c, &[]), None, "a headset config is not a sound card");
        assert_eq!(parse_asound_bt("device \"not a mac\""), None);
    }

    #[test]
    fn headphones_are_told_from_other_bluetooth_devices() {
        let buds = "Device 08:DF:1F:AA:BB:CC (public)\n\tName: Soundcore Liberty 4\n\tIcon: audio-headset\n\tPaired: yes\n\tUUID: Audio Sink                (0000110b-0000-1000-8000-00805f9b34fb)\n";
        let wii = "Device 00:22:D7:AD:BE:D4 (public)\n\tName: Nintendo RVL-CNT-01\n\tIcon: input-gaming\n\tUUID: Human Interface Device    (00001124-0000-1000-8000-00805f9b34fb)\n";
        let speaker = "Device AA:BB:CC:00:00:02 (public)\n\tName: JBL Flip 6\n\tIcon: audio-card\n";
        assert!(is_audio_sink(buds) && is_audio_sink(speaker) && !is_audio_sink(wii));
        assert_eq!(parse_bt_name(buds).as_deref(), Some("Soundcore Liberty 4"));
        assert_eq!(parse_bt_name("Device X\n"), None);
    }

    #[test]
    fn a_failed_headset_connection_is_put_in_words() {
        let a = "[bluetooth]# Attempting to pair\n\x1b[0;91mFailed to pair: org.bluez.Error.AuthenticationFailed\x1b[0m\n";
        assert_eq!(bt_failure(a), ": the headset refused the pairing");
        assert_eq!(bt_failure("Failed to connect: org.bluez.Error.Failed br-connection-profile-unavailable"), ": the headset's sound profile is not available");
        assert_eq!(bt_failure("Failed to connect: org.bluez.Error.Failed page-timeout"), ": it did not answer (is it switched on and close?)");
        assert_eq!(bt_failure("Connection successful"), "");
        assert_eq!(bt_failure("Failed to pair: org.bluez.Error.Whatever"), ": pair: org.bluez.Error.Whatever");
    }

    #[test]
    fn mixer_output_gives_the_level_and_the_mute_switch() {
        let on = "Simple mixer control 'Master',0\n  Capabilities: pvolume pswitch\n  Front Left: Playback 56 [87%] [-6.00dB] [on]\n  Front Right: Playback 56 [87%] [-6.00dB] [on]\n";
        let off = "  Mono: Playback 0 [0%] [off]\n";
        let no_switch = "  Front Left: Playback 120 [100%]\n";
        assert_eq!(parse_mixer_level(on), Some((87, false)));
        assert_eq!(parse_mixer_level(off), Some((0, true)));
        assert_eq!(parse_mixer_level(no_switch), Some((100, false)));
        assert_eq!(parse_mixer_level("amixer: Unable to find simple control"), None);
    }

    #[test]
    fn the_other_controls_of_a_laptop_card_are_opened_so_one_knob_decides() {
        let names: Vec<String> = ["Master", "Headphone", "Speaker", "PCM", "Mic", "Auto-Mute Mode"].iter().map(|s| s.to_string()).collect();
        assert_eq!(secondary_controls(&names, "Master"), vec!["Speaker", "Headphone", "PCM"]);
        // Without a Master the first of the usual ones is the knob, and the rest are opened.
        let names: Vec<String> = ["PCM", "Speaker"].iter().map(|s| s.to_string()).collect();
        assert_eq!(pick_volume_control(&names).as_deref(), Some("PCM"));
        assert_eq!(secondary_controls(&names, "PCM"), vec!["Speaker"]);
        assert!(secondary_controls(&["Mic".to_string()], "Master").is_empty());
    }

    #[test]
    fn a_headsets_pcm_is_found_by_its_address_and_its_level_is_read_as_a_percent() {
        let list = "/org/bluealsa/hci0/dev_AA_BB_CC_00_00_01/a2dpsrc/sink\n/org/bluealsa/hci0/dev_08_DF_1F_AA_BB_CC/a2dpsrc/sink\n/org/bluealsa/hci0/dev_08_DF_1F_AA_BB_CC/hfpag/source\n";
        assert_eq!(parse_bt_pcm_path(list, "08:df:1f:aa:bb:cc").as_deref(), Some("/org/bluealsa/hci0/dev_08_DF_1F_AA_BB_CC/a2dpsrc/sink"));
        assert_eq!(parse_bt_pcm_path(list, "11:22:33:44:55:66"), None);
        assert_eq!(parse_bt_pcm_path("", "08:df:1f:aa:bb:cc"), None);
        assert_eq!(parse_bt_volume("Volume: L: 127 R: 127\n"), Some(100));
        assert_eq!(parse_bt_volume("Volume: L: 64 R: 64"), Some(50));
        assert_eq!(parse_bt_volume("L: 0 R: 0"), Some(0));
        assert_eq!(parse_bt_volume("L: 300 R: 300"), None);
        assert_eq!(parse_bt_volume("nothing"), None);
    }

    #[test]
    fn controllers_are_counted_the_way_the_devices_screen_lists_them() {
        let guitar = "I: Bus=0005 Vendor=12ba Product=0100 Version=0108\nN: Name=\"Guitar Hero4 for PlayStation (R) 3\"\nH: Handlers=js0 event5 \nB: PROP=0\n\n";
        let kbd = "I: Bus=0011 Vendor=0001 Product=0001 Version=ab41\nN: Name=\"AT Translated Set 2 keyboard\"\nH: Handlers=sysrq kbd event1 leds \nB: EV=120013\n\n";
        let drums = "I: Bus=0005 Vendor=12ba Product=0210 Version=0108\nN: Name=\"Harmonix Drum Kit for PlayStation (R) 3\"\nH: Handlers=event6 js1 \nB: PROP=0\n";
        assert_eq!(parse_pads(&format!("{kbd}{guitar}{drums}")).len(), 2);
        assert_eq!(parse_pads(kbd).len(), 0);
    }

    #[test]
    fn the_device_mounted_at_data_is_read_from_proc_mounts() {
        let m = "/dev/root / ext4 rw 0 0\n/dev/sdb4 /data ext4 rw,noatime 0 0\ntmpfs /tmp tmpfs rw 0 0\n/dev/sda1 /media/songs ext4 ro 0 0\n";
        assert_eq!(parse_data_mount_source(m).as_deref(), Some("/dev/sdb4"));
        assert_eq!(parse_data_mount_source("systemd-1 /data autofs rw 0 0\n"), None);
        assert_eq!(parse_data_mount_source("/dev/sda1 /media/data ext4 rw 0 0\n"), None);
        assert_eq!(parse_data_mount_source(""), None);
    }

    #[test]
    fn unused_room_after_the_data_partition_is_found() {
        let cmd = "root=PARTUUID=aaa systemd.mount-extra=PARTUUID=6d5a1c52-0002:/data:ext4:rw,noatime quiet";
        assert_eq!(parse_data_partuuid(cmd).as_deref(), Some("6d5a1c52-0002"));
        assert_eq!(parse_data_partuuid("root=/dev/sda2 systemd.mount-extra=PARTUUID=x:/other:ext4"), None);
        assert_eq!(parse_data_partuuid("quiet"), None);
        // A 256 GB stick (500,118,192 sectors) with the image's 700 MB data partition at the end of a 5 GiB layout.
        assert_eq!(slack_sectors(500_118_192, 10_000_000, 1_433_600) / 2 / 1024 / 1024, 233);
        assert_eq!(slack_sectors(11_433_600, 10_000_000, 1_433_600), 0);
        assert_eq!(slack_sectors(5, 10, 10), 0);
    }

    #[test]
    fn the_space_kept_free_is_a_tenth_between_one_and_a_half_and_four_gb() {
        assert_eq!(reserve_kib(8_000_000), 1_500_000);
        assert_eq!(reserve_kib(30_000_000), 3_000_000);
        assert_eq!(reserve_kib(900_000_000), 4_000_000);
    }

    #[test]
    fn internal_song_sources_are_shown_with_their_folder() {
        assert_eq!(parse_sources("/data/songs/MyDrive\n/data/songs/MyDrive/Rock\n/media/songs/Songs\n/media/songs\n"), vec!["internal: MyDrive", "internal: MyDrive/Rock", "Songs", "the whole drive"]);
    }

    #[test]
    fn default_output_avoids_screens() {
        let out = "card 0: Generic [HDA ATI HDMI], device 3: HDMI 0 [HDMI 0]\ncard 1: Generic_1 [HD-Audio Generic], device 0: ALC285 Analog [ALC285 Analog]\n";
        let outs = parse_aplay(out);
        assert_eq!(best_output(&outs).map(|o| o.card), Some(1));
        assert_eq!(best_output(&outs[..1]).map(|o| o.card), Some(0));
        assert_eq!(best_output(&[]), None);
    }

    #[test]
    fn mixer_helpers() {
        let sc = "Simple mixer control 'Master',0\nSimple mixer control 'PCM',0\nSimple mixer control 'Mic',0\n";
        let names = parse_scontrols(sc);
        assert_eq!(names, vec!["Master", "PCM", "Mic"]);
        assert_eq!(pick_volume_control(&names).as_deref(), Some("Master"));
        assert_eq!(pick_volume_control(&["Mic".to_string()]), None);
        assert_eq!(parse_percent("  Front Left: Playback 40 [62%] [-12.00dB] [on]"), Some(62));
        assert_eq!(parse_percent("no percent"), None);
    }

    #[test]
    fn test_tone_is_a_valid_wav() {
        let w = wav_bytes(0.5);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(&w[8..12], b"WAVE");
        assert_eq!(w.len(), 44 + (48_000.0 * 0.5) as usize * 4);
        // fades in from silence
        assert_eq!(&w[44..48], &[0, 0, 0, 0]);
    }

    #[test]
    fn parses_bluetooth_output() {
        let out = "Device 00:22:D7:AD:BE:D4 Nintendo RVL-CNT-01\nDevice AA:BB:CC:00:00:01 Logitech K380\n";
        let d = parse_bt_devices(out);
        assert_eq!(d[0], ("00:22:D7:AD:BE:D4".into(), "Nintendo RVL-CNT-01".into()));
        assert_eq!(d[1].1, "Logitech K380");
        assert_eq!(parse_bt_info("Name: x\n\tPaired: no\n\tTrusted: yes\n\tConnected: yes\n"), (true, true));
        assert_eq!(parse_bt_info("\tPaired: no\n\tTrusted: no\n\tConnected: no\n"), (false, false));
        assert!(is_mac_like("AA-BB-CC-DD-EE-FF") && !is_mac_like("Logitech K380"));
    }

    #[test]
    fn parses_update_check_output() {
        assert_eq!(parse_check("yargos-update: installed 0.15.0, latest 0.16.0\nyargos-update: update available: 0.16.0\n"), (Some("0.16.0".into()), true));
        assert_eq!(parse_check("yargos-update: installed 0.15.0, latest 0.15.0\nyargos-update: up to date\n"), (Some("0.15.0".into()), false));
        assert_eq!(parse_check("garbage"), (None, false));
        assert_eq!(clean_log("yargos-update: up to date\n\n"), vec!["up to date"]);
    }

    #[test]
    fn parses_mounts_and_df() {
        let mounts = "systemd-1 /media/songs autofs rw 0 0\n/dev/sda1 /media/songs exfat ro,noatime 0 0\n";
        assert_eq!(parse_mount(mounts, "/media/songs"), Some(("/dev/sda1".into(), "exfat".into())));
        assert_eq!(parse_mount("systemd-1 /media/songs autofs rw 0 0\n", "/media/songs"), None);
        let df = "Filesystem 1K-blocks Used Available Use% Mounted on\n/dev/sda1 976762584 464000000 512762584 48% /media/songs\n";
        assert_eq!(parse_df(df), Some((976762584, 512762584)));
        assert_eq!(human(512762584), "489 GB");
        assert_eq!(human(2 * 1024 * 1024), "2.0 GB");
        assert_eq!(human(100 * 1024), "100 MB");
    }

    #[test]
    fn strips_ansi_and_carriage_returns() {
        assert_eq!(strip_ansi("\x1b[1;90mhi\x1b[0m\r\n"), "hi\n");
    }

    #[test]
    fn auto_update_setting_round_trips() {
        // Parsing only: the file path is fixed to /data on the appliance.
        let on = "# x\nAUTO_UPDATE=yes\n";
        let off = "AUTO_UPDATE=no\n";
        assert!(!off.lines().all(|l| l.trim() != "AUTO_UPDATE=no"));
        assert!(on.lines().all(|l| l.trim() != "AUTO_UPDATE=no"));
    }

    #[test]
    fn disk_list_lines_are_parsed() {
        let out = "/dev/sdb|256060514304|WDC WDS250G1B0B|sata|0\n/dev/sdc|126437212160|USB 3.0 FD|usb|1\n/dev/nvme0n1|512110190592|Samsung SSD|nvme|0\ngarbage\n";
        let d = parse_disks(out);
        assert_eq!(d.len(), 3);
        assert_eq!(d[0], Disk { path: "/dev/sdb".into(), bytes: 256060514304, model: "WDC WDS250G1B0B".into(), removable: false });
        assert!(d[1].removable);
        assert_eq!(d[0].size_label(), "256 GB");
        assert_eq!(d[2].label(), "Samsung SSD (512 GB)");
        assert_eq!(Disk { path: "/dev/sda".into(), bytes: 2_000_398_934_016, model: "X".into(), removable: false }.size_label(), "2.0 TB");
    }

    #[test]
    fn installer_output_lines_are_understood() {
        assert_eq!(parse_install_line("STEP 3/6 Copying the system (a few minutes)"), InstallLine::Step("Copying the system (a few minutes) (step 3 of 6)".into()));
        assert_eq!(parse_install_line("DONE\n"), InstallLine::Done);
        assert_eq!(parse_install_line("ERROR Could not partition /dev/sdb"), InstallLine::Error("Could not partition /dev/sdb".into()));
        assert_eq!(parse_install_line("cp: something"), InstallLine::Other);
    }

    #[test]
    fn song_sources_are_shown_by_folder_name() {
        assert_eq!(parse_sources("/media/songs/Songs\n/media/songs/Rock Band\n"), vec!["Songs", "Rock Band"]);
        assert_eq!(parse_sources("/media/songs\n"), vec!["the whole drive"]);
        assert!(parse_sources("").is_empty());
    }

    #[test]
    fn wiimotes_are_recognised_from_the_hid_uevent() {
        let wii = "DRIVER=hid-generic\nHID_ID=0005:0000057E:00000306\nHID_NAME=Nintendo RVL-CNT-01\nHID_UNIQ=00:22:D7:AD:BE:D4\n";
        assert_eq!(parse_wiimote_uevent(wii), Some("00:22:d7:ad:be:d4".into()));
        assert_eq!(parse_wiimote_uevent("HID_ID=0005:0000057E:00000330\n"), Some(String::new()));
        assert_eq!(parse_wiimote_uevent("HID_ID=0003:0000046D:0000C534\nHID_UNIQ=\n"), None);
        assert_eq!(parse_wiimote_uevent("HID_ID=0005:000012BA:00000100\n"), None); // our own virtual guitar
    }

    #[test]
    fn midi_clients_cards_and_pads_are_read_from_proc() {
        let seq = "Client info\n  cur  clients : 3\nClient   0 : \"System\" [Kernel]\n  Port   0 : \"Timer\" (Rwe-)\nClient  14 : \"Midi Through\" [Kernel]\n  Port   0 : \"Midi Through Port-0\" (RWe-)\nClient  20 : \"P-143\" [Kernel]\n  Port   0 : \"P-143 MIDI 1\" (RWeX)\n";
        assert_eq!(parse_seq_clients(seq), vec![("P-143".to_string(), "P-143 MIDI 1".to_string())]);
        assert!(parse_seq_clients("Client info\n  cur  clients : 1\nClient   0 : \"System\" [Kernel]\n").is_empty());
        let cards = " 0 [Intel          ]: HDA-Intel - HDA Intel\n                      HDA Intel at 0xfebf0000 irq 28\n 1 [Microphone     ]: USB-Audio - Logitech USB Microphone\n                      Logitech Logitech USB Microphone at usb-0000:00:14.0-1, full speed\n";
        assert_eq!(parse_cards(cards), vec!["HDA Intel", "Logitech USB Microphone"]);
        let input = "I: Bus=0003 Vendor=12ba Product=0100 Version=0110\nN: Name=\"Guitar Hero4 for PlayStation (R) 3\"\nH: Handlers=js0 event5 \n\nI: Bus=0011 Vendor=0001 Product=0001\nN: Name=\"AT Translated Set 2 keyboard\"\nH: Handlers=sysrq kbd event1 leds \n";
        assert_eq!(parse_pads(input), vec!["Guitar Hero4 for PlayStation (R) 3"]);
    }
}
