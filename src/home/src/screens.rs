// Multi-monitor policy for the session (no window manager and no desktop to do it for us):
//  - every connected screen shows the same picture (mirror), at the biggest resolution they all have;
//  - with the laptop lid shut and an external screen connected, the laptop's own panel is turned off and the
//    external screen carries on alone;
//  - with only the laptop's panel, or a lone external screen, it simply uses its preferred mode;
//  - a mode chosen in SYSTEM > Display (`Want`, kept in /data/yargos.conf) wins whenever every shown screen has that size.
// `plan` is pure and unit tested; `apply`/`watch` talk to the X server through RandR.

use crate::event::Event;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

#[derive(Clone, Debug, PartialEq)]
pub struct Mode {
    pub id: u32,
    pub w: u16,
    pub h: u16,
    pub hz: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Out {
    pub id: u32,
    pub name: String,
    pub connected: bool,
    pub internal: bool,
    pub modes: Vec<Mode>,
    /// The mode the screen says it prefers (its native one).
    pub preferred: Option<u32>,
    pub crtcs: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub w: u16,
    pub h: u16,
    /// (output, mode), all placed at 0,0.
    pub outs: Vec<(u32, u32)>,
    pub primary: u32,
}

/// A mode chosen in SYSTEM > Display: a size and a refresh rate (None: the best rate for that size). Kept in /data/yargos.conf
/// as `SCREEN_MODE=1920x1080` or `SCREEN_MODE=1920x1080@59.94`; no line means Automatic (the screen's own preferred mode).
/// A 4K TV prefers 3840x2160, which a small graphics chip cannot draw YARG at 60 frames a second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Want {
    pub w: u16,
    pub h: u16,
    pub hz: Option<f64>,
}

impl Want {
    pub fn parse(s: &str) -> Option<Want> {
        let (size, hz) = match s.trim().split_once('@') {
            Some((a, b)) => (a, Some(b.parse::<f64>().ok().filter(|v| *v > 0.0 && *v < 1000.0)?)),
            None => (s.trim(), None),
        };
        let (w, h) = size.split_once('x')?;
        let (w, h) = (w.parse::<u16>().ok()?, h.parse::<u16>().ok()?);
        (w > 0 && h > 0).then_some(Want { w, h, hz })
    }

    pub fn text(&self) -> String {
        match self.hz {
            Some(hz) => format!("{}x{}@{}", self.w, self.h, hz_text(hz)),
            None => format!("{}x{}", self.w, self.h),
        }
    }
}

/// A refresh rate as it is shown and saved: 60.0003 -> "60", 59.9394 -> "59.94".
pub fn hz_text(hz: f64) -> String {
    if (hz - hz.round()).abs() < 0.05 { format!("{:.0}", hz.round()) } else { format!("{hz:.2}") }
}

/// SYSTEM > Display: what can be chosen and what is shown now. Modes are (width, height, Hz).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DisplayInfo {
    /// The main screen's connector ("HDMI-A-0"); empty when no screen is seen.
    pub name: String,
    /// Every mode that can be chosen (see `choices`).
    pub modes: Vec<(u16, u16, f64)>,
    /// What Automatic gives on the main screen, and what it shows now.
    pub auto: Option<(u16, u16, f64)>,
    pub now: Option<(u16, u16, f64)>,
    /// The saved choice (None: Automatic).
    pub want: Option<Want>,
}

/// Connectors that are the laptop's own panel.
pub fn is_internal(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("edp") || n.starts_with("lvds") || n.starts_with("dsi")
}

/// `/proc/acpi/button/lid/*/state` -> is the lid shut?
pub fn parse_lid(state: &str) -> bool {
    state.to_ascii_lowercase().contains("closed")
}

pub fn lid_closed() -> bool {
    let Ok(dir) = std::fs::read_dir("/proc/acpi/button/lid") else { return false };
    dir.filter_map(|e| e.ok()).any(|e| std::fs::read_to_string(e.path().join("state")).map(|s| parse_lid(&s)).unwrap_or(false))
}

fn best_mode<'a>(o: &'a Out, w: u16, h: u16) -> Option<&'a Mode> {
    let mut same: Vec<&Mode> = o.modes.iter().filter(|m| m.w == w && m.h == h).collect();
    // The preferred mode if it is this size, otherwise the highest refresh rate.
    same.sort_by(|a, b| (Some(b.id) == o.preferred).cmp(&(Some(a.id) == o.preferred)).then(b.hz.partial_cmp(&a.hz).unwrap_or(std::cmp::Ordering::Equal)));
    same.into_iter().next()
}

/// The screen's own best mode: its preferred one, else the biggest.
fn native_mode(o: &Out) -> Option<&Mode> {
    o.preferred.and_then(|p| o.modes.iter().find(|m| m.id == p)).or_else(|| o.modes.iter().max_by_key(|m| m.w as u32 * m.h as u32))
}

/// The mode of this size for a chosen rate (the closest one), or with no rate the preferred mode if it has this size, else
/// the one nearest 60 Hz (a TV's 1080p list can start at 120 Hz, which only makes the game work harder).
fn mode_for(o: &Out, w: u16, h: u16, hz: Option<f64>) -> Option<&Mode> {
    let mut same: Vec<&Mode> = o.modes.iter().filter(|m| m.w == w && m.h == h).collect();
    same.sort_by_key(|m| Some(m.id) != o.preferred); // (equal rates: the preferred timing wins)
    let near = |t: f64| same.iter().copied().min_by(|a, b| (a.hz - t).abs().partial_cmp(&(b.hz - t).abs()).unwrap_or(Ordering::Equal));
    match hz {
        Some(t) => near(t),
        None => same.first().copied().filter(|m| Some(m.id) == o.preferred).or_else(|| near(60.0)),
    }
}

/// The screens that show the picture: every connected one, but with the lid shut only the external ones (if any).
fn active(outs: &[Out], lid_closed: bool) -> Vec<&Out> {
    let connected: Vec<&Out> = outs.iter().filter(|o| o.connected && !o.modes.is_empty()).collect();
    let external: Vec<&Out> = connected.iter().copied().filter(|o| !o.internal).collect();
    if lid_closed && !external.is_empty() { external } else { connected }
}

/// The main screen: an external one if there is one.
fn main_of<'a>(active: &[&'a Out]) -> Option<&'a Out> {
    active.iter().find(|o| !o.internal).or(active.first()).copied()
}

pub fn plan(outs: &[Out], lid_closed: bool, want: Option<Want>) -> Option<Plan> {
    let active = active(outs, lid_closed);
    let main = main_of(&active)?;

    // The chosen mode, if every screen has its size.
    if let Some(wt) = want {
        let picks: Option<Vec<(u32, u32)>> = active.iter().map(|o| mode_for(o, wt.w, wt.h, wt.hz).map(|m| (o.id, m.id))).collect();
        if let Some(outs) = picks {
            return Some(Plan { w: wt.w, h: wt.h, outs, primary: main.id });
        }
    }

    // A single screen just uses the mode it prefers (its native one), not the biggest it can be talked into.
    if active.len() == 1 {
        let m = native_mode(main)?;
        return Some(Plan { w: m.w, h: m.h, outs: vec![(main.id, m.id)], primary: main.id });
    }

    // The biggest resolution every active screen has.
    let mut common: Vec<(u16, u16)> = active[0].modes.iter().map(|m| (m.w, m.h)).collect();
    common.sort();
    common.dedup();
    common.retain(|&(w, h)| active.iter().all(|o| best_mode(o, w, h).is_some()));
    if let Some(&(w, h)) = common.iter().max_by_key(|&&(w, h)| w as u32 * h as u32) {
        let outs: Vec<(u32, u32)> = active.iter().map(|o| (o.id, best_mode(o, w, h).unwrap().id)).collect();
        return Some(Plan { w, h, outs, primary: main.id });
    }
    // Nothing in common: the main screen alone at its own preferred mode.
    let m = native_mode(main)?;
    Some(Plan { w: m.w, h: m.h, outs: vec![(main.id, m.id)], primary: main.id })
}

/// The modes SYSTEM > Display offers: the sizes every shown screen has, at the main screen's rates; biggest first, then
/// fastest. Nothing below 1280x720 (the dashboard is laid out for 720 lines and up) unless that is all there is.
pub fn choices(outs: &[Out], lid_closed: bool) -> Vec<(u16, u16, f64)> {
    let active = active(outs, lid_closed);
    let Some(main) = main_of(&active) else { return vec![] };
    let mut v: Vec<(u16, u16, f64)> =
        main.modes.iter().filter(|m| active.iter().all(|o| o.modes.iter().any(|x| x.w == m.w && x.h == m.h))).map(|m| (m.w, m.h, m.hz)).collect();
    let big = |m: &(u16, u16, f64)| m.0 >= 1280 && m.1 >= 720;
    if v.iter().any(big) {
        v.retain(big);
    }
    v.sort_by(|a, b| (b.0 as u32 * b.1 as u32).cmp(&(a.0 as u32 * a.1 as u32)).then(b.0.cmp(&a.0)).then(b.2.partial_cmp(&a.2).unwrap_or(Ordering::Equal)));
    v.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1 && hz_text(a.2) == hz_text(b.2));
    v
}

/// A mode being tried (SYSTEM > Display asks "keep it?" and undoes it by itself): it wins over the saved choice until it
/// is kept or undone. `Some(None)` tries Automatic.
static TRIAL: Mutex<Option<Option<Want>>> = Mutex::new(None);

pub fn set_trial(t: Option<Option<Want>>) {
    *TRIAL.lock().unwrap_or_else(|e| e.into_inner()) = t;
}

/// The mode to use now: the one being tried, else the saved one.
fn wanted() -> Option<Want> {
    let trial = *TRIAL.lock().unwrap_or_else(|e| e.into_inner());
    trial.unwrap_or_else(crate::sys::screen_mode_saved)
}

// ---- talking to the X server ---------------------------------------------------------------------

fn read_outputs(conn: &RustConnection, root: Window) -> Result<(Vec<Out>, u32), String> {
    let res = conn.randr_get_screen_resources(root).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
    let modes: HashMap<u32, Mode> = res
        .modes
        .iter()
        .filter(|m| u32::from(m.mode_flags) & (u32::from(randr::ModeFlag::INTERLACE) | u32::from(randr::ModeFlag::DOUBLE_SCAN)) == 0 && m.htotal > 0 && m.vtotal > 0)
        .map(|m| (m.id, Mode { id: m.id, w: m.width, h: m.height, hz: m.dot_clock as f64 / (m.htotal as f64 * m.vtotal as f64) }))
        .collect();
    let mut outs = vec![];
    for &o in &res.outputs {
        let info = conn.randr_get_output_info(o, res.config_timestamp).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        let name = String::from_utf8_lossy(&info.name).to_string();
        let list: Vec<Mode> = info.modes.iter().filter_map(|id| modes.get(id).cloned()).collect();
        outs.push(Out {
            id: o,
            internal: is_internal(&name),
            name,
            connected: info.connection == randr::Connection::CONNECTED,
            preferred: info.modes.iter().take(info.num_preferred as usize).find(|id| modes.contains_key(id)).copied(),
            modes: list,
            crtcs: info.crtcs.clone(),
        });
    }
    Ok((outs, res.config_timestamp))
}

/// What the CRTCs show now: (crtc, mode, x, y, outputs), only the enabled ones.
fn current(conn: &RustConnection, root: Window) -> Result<Vec<(u32, u32, i16, i16, Vec<u32>)>, String> {
    let res = conn.randr_get_screen_resources_current(root).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
    let mut v = vec![];
    for &c in &res.crtcs {
        let i = conn.randr_get_crtc_info(c, res.config_timestamp).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        if i.mode != 0 {
            v.push((c, i.mode, i.x, i.y, i.outputs.clone()));
        }
    }
    Ok(v)
}

fn already(plan: &Plan, cur: &[(u32, u32, i16, i16, Vec<u32>)]) -> bool {
    cur.len() == plan.outs.len() && plan.outs.iter().all(|(o, m)| cur.iter().any(|(_, cm, x, y, os)| cm == m && *x == 0 && *y == 0 && os.contains(o)))
}

/// Make the X server match the plan. Returns the new screen size if something changed.
fn apply(conn: &RustConnection, root: Window, outs: &[Out], cfg_ts: u32, plan: &Plan) -> Result<Option<(u16, u16)>, String> {
    let cur = current(conn, root)?;
    if already(plan, &cur) {
        return Ok(None);
    }
    let res = conn.randr_get_screen_resources_current(root).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
    // A CRTC for each output: the one it already uses if possible, otherwise any free one it can drive.
    let mut used: Vec<u32> = vec![];
    let mut assign: Vec<(u32, u32, u32)> = vec![]; // (crtc, output, mode)
    for &(oid, mode) in &plan.outs {
        let out = outs.iter().find(|o| o.id == oid).ok_or("unknown output")?;
        let mine = cur.iter().find(|c| c.4.contains(&oid)).map(|c| c.0).filter(|c| !used.contains(c));
        let crtc = mine.or_else(|| out.crtcs.iter().copied().find(|c| !used.contains(c) && res.crtcs.contains(c))).ok_or("no free CRTC")?;
        used.push(crtc);
        assign.push((crtc, oid, mode));
    }
    // An output that already shows exactly this must not be touched: switching it off and on again makes an HDMI
    // TV lose the signal and re-sync, which shows as torn, corrupted pictures for a few seconds.
    let geo = conn.get_geometry(root).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
    let same_size = (geo.width, geo.height) == (plan.w, plan.h);
    let keep = |crtc: u32, out: u32, mode: u32| same_size && cur.iter().any(|c| c.0 == crtc && c.1 == mode && c.2 == 0 && c.3 == 0 && c.4 == [out]);
    let todo: Vec<(u32, u32, u32)> = assign.iter().copied().filter(|&(c, o, m)| !keep(c, o, m)).collect();
    // Everything else off first (the screen cannot shrink under an active CRTC), then the new size, then the screens.
    for c in &res.crtcs {
        if !assign.iter().any(|&(k, o, m)| k == *c && keep(k, o, m)) {
            let _ = conn.randr_set_crtc_config(*c, x11rb::CURRENT_TIME, cfg_ts, 0, 0, 0, randr::Rotation::ROTATE0, &[]);
        }
    }
    if !same_size {
        conn.randr_set_screen_size(root, plan.w, plan.h, plan.w as u32 * 254 / 960, plan.h as u32 * 254 / 960).map_err(|e| e.to_string())?;
    }
    for (crtc, out, mode) in &todo {
        let r = conn
            .randr_set_crtc_config(*crtc, x11rb::CURRENT_TIME, cfg_ts, 0, 0, *mode, randr::Rotation::ROTATE0, &[*out])
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        if r.status != randr::SetConfig::SUCCESS {
            return Err(format!("could not set the mode on output {out}: {:?}", r.status));
        }
    }
    let _ = conn.randr_set_output_primary(root, plan.primary);
    conn.flush().map_err(|e| e.to_string())?;
    Ok(Some((plan.w, plan.h)))
}

/// Look at the screens and the lid and fix the layout if it is not right. `Ok(Some(size))` if it changed.
pub fn configure(conn: &RustConnection, root: Window) -> Result<Option<(u16, u16)>, String> {
    let (outs, ts) = read_outputs(conn, root)?;
    match plan(&outs, lid_closed(), wanted()) {
        Some(p) => apply(conn, root, &outs, ts, &p),
        None => Ok(None),
    }
}

/// `yargos-home screens set WxH`: put the first connected screen in that mode (a test: the watcher then puts it back).
pub fn force(size: &str) -> i32 {
    let Some((w, h)) = size.split_once('x').and_then(|(a, b)| Some((a.parse::<u16>().ok()?, b.parse::<u16>().ok()?))) else {
        eprintln!("usage: yargos-home screens set WIDTHxHEIGHT");
        return 2;
    };
    let Ok((conn, num)) = RustConnection::connect(None) else { return 1 };
    let root = conn.setup().roots[num].root;
    let Ok((outs, ts)) = read_outputs(&conn, root) else { return 1 };
    let Some(o) = outs.iter().find(|o| o.connected) else { return 1 };
    let Some(m) = best_mode(o, w, h) else {
        eprintln!("{} has no {w}x{h} mode", o.name);
        return 1;
    };
    let p = Plan { w, h, outs: vec![(o.id, m.id)], primary: o.id };
    match apply(&conn, root, &outs, ts, &p) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// `yargos-home screens`: what the launcher sees (outputs, modes, the lid) and what it would do (diagnostics).
pub fn report() -> i32 {
    let Ok((conn, num)) = RustConnection::connect(None) else { eprintln!("cannot connect to the X server"); return 1 };
    let root = conn.setup().roots[num].root;
    let (outs, _) = match read_outputs(&conn, root) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let lid = lid_closed();
    println!("lid closed: {lid}");
    println!("chosen (SYSTEM > Display): {}", wanted().map(|w| w.text()).unwrap_or_else(|| "automatic".into()));
    for o in &outs {
        let pref = o.preferred.and_then(|p| o.modes.iter().find(|m| m.id == p)).map(|m| format!("{}x{}", m.w, m.h)).unwrap_or_default();
        println!("{}  connected={} internal={} modes={} preferred={pref}", o.name, o.connected, o.internal, o.modes.len());
    }
    let ch: Vec<String> = choices(&outs, lid).iter().map(|&(w, h, hz)| format!("{w}x{h}@{}", hz_text(hz))).collect();
    println!("choices: {}", ch.join(" "));
    match plan(&outs, lid, wanted()) {
        Some(p) => println!("plan: {}x{}, outputs {:?}, primary {}", p.w, p.h, p.outs, p.primary),
        None => println!("plan: none"),
    }
    if let Ok(cur) = current(&conn, root) {
        println!("now: {cur:?}");
    }
    0
}

/// Set the screens up now on a connection of its own: `Some(size)` if the size changed (the window must follow).
pub fn configure_now() -> Option<(u16, u16)> {
    let Ok((conn, num)) = RustConnection::connect(None) else { return None };
    let root = conn.setup().roots[num].root;
    match configure(&conn, root) {
        Ok(Some((w, h))) => {
            eprintln!("yargos-home: screens set up: {w}x{h}");
            Some((w, h))
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!("yargos-home: could not set up the screens: {e}");
            None
        }
    }
}

/// What SYSTEM > Display shows (empty without an X server or a screen).
pub fn display_info() -> DisplayInfo {
    let want = crate::sys::screen_mode_saved();
    let Ok((conn, num)) = RustConnection::connect(None) else { return DisplayInfo { want, ..Default::default() } };
    let root = conn.setup().roots[num].root;
    let Ok((outs, _)) = read_outputs(&conn, root) else { return DisplayInfo { want, ..Default::default() } };
    let lid = lid_closed();
    let act = active(&outs, lid);
    let Some(main) = main_of(&act) else { return DisplayInfo { want, ..Default::default() } };
    let of = |id: u32| main.modes.iter().find(|m| m.id == id).map(|m| (m.w, m.h, m.hz));
    let auto = plan(&outs, lid, None).and_then(|p| p.outs.iter().find(|o| o.0 == main.id).and_then(|o| of(o.1)));
    let now = current(&conn, root).ok().and_then(|cur| cur.iter().find(|c| c.4.contains(&main.id)).and_then(|c| of(c.1)));
    DisplayInfo { name: main.name.clone(), modes: choices(&outs, lid), auto, now, want }
}

/// Re-check every couple of seconds (a plugged-in cable and the lid are noticed here) and tell the main loop when
/// the screen size changed.
pub fn spawn_watcher(tx: Sender<Event>) {
    std::thread::spawn(move || {
        let Ok((conn, num)) = RustConnection::connect(None) else { return };
        let root = conn.setup().roots[num].root;
        loop {
            std::thread::sleep(Duration::from_secs(2));
            match configure(&conn, root) {
                Ok(Some((w, h))) => {
                    eprintln!("yargos-home: screens changed: {w}x{h}");
                    let _ = tx.send(Event::ScreenChanged);
                }
                Ok(None) => {}
                Err(e) => eprintln!("yargos-home: screen check failed: {e}"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: u32, w: u16, h: u16, hz: f64) -> Mode {
        Mode { id, w, h, hz }
    }
    fn out(id: u32, name: &str, connected: bool, modes: Vec<Mode>, pref: Option<u32>) -> Out {
        Out { id, name: name.into(), connected, internal: is_internal(name), modes, preferred: pref, crtcs: vec![id + 100] }
    }
    fn laptop() -> Out {
        out(1, "eDP", true, vec![m(10, 1920, 1080, 60.0), m(11, 1280, 720, 60.0)], Some(10))
    }
    fn tv() -> Out {
        out(2, "HDMI-A-0", true, vec![m(20, 3840, 2160, 30.0), m(21, 1920, 1080, 60.0), m(22, 1920, 1080, 50.0), m(23, 1280, 720, 60.0)], Some(20))
    }

    #[test]
    fn a_lone_panel_uses_its_preferred_mode() {
        let p = plan(&[laptop(), out(2, "HDMI-A-0", false, vec![], None)], false, None).unwrap();
        assert_eq!(p, Plan { w: 1920, h: 1080, outs: vec![(1, 10)], primary: 1 });
    }

    #[test]
    fn a_lone_screen_uses_its_preferred_mode_not_its_biggest() {
        let odd = out(5, "Virtual-1", true, vec![m(50, 5120, 2160, 60.0), m(51, 1280, 800, 60.0)], Some(51));
        let p = plan(&[odd], false, None).unwrap();
        assert_eq!((p.w, p.h, p.outs), (1280, 800, vec![(5, 51)]));
    }

    #[test]
    fn hdmi_plugged_in_mirrors_at_the_biggest_size_both_have() {
        let p = plan(&[laptop(), tv()], false, None).unwrap();
        assert_eq!((p.w, p.h), (1920, 1080)); // not the TV's 4K: the laptop cannot show it
        assert_eq!(p.outs, vec![(1, 10), (2, 21)]); // the 60 Hz one on the TV
        assert_eq!(p.primary, 2); // the external screen is primary
    }

    #[test]
    fn lid_shut_with_hdmi_turns_the_panel_off_and_keeps_the_tv_on() {
        let p = plan(&[laptop(), tv()], true, None).unwrap();
        assert_eq!(p.outs.len(), 1);
        assert_eq!(p.outs[0].0, 2);
        assert_eq!((p.w, p.h), (3840, 2160)); // alone it uses its own preferred mode
    }

    #[test]
    fn lid_shut_without_an_external_screen_leaves_the_panel_on() {
        let p = plan(&[laptop(), out(2, "HDMI-A-0", false, vec![], None)], true, None).unwrap();
        assert_eq!(p.outs, vec![(1, 10)]);
    }

    #[test]
    fn no_common_size_falls_back_to_the_external_screen_alone() {
        let odd = out(3, "HDMI-A-1", true, vec![m(30, 1024, 768, 60.0)], Some(30));
        let p = plan(&[laptop(), odd], false, None).unwrap();
        assert_eq!(p.outs, vec![(3, 30)]);
        assert_eq!((p.w, p.h), (1024, 768));
    }

    #[test]
    fn several_screens_all_mirror() {
        let dp = out(4, "DP-1", true, vec![m(40, 1920, 1080, 60.0), m(41, 1280, 720, 60.0)], Some(40));
        let p = plan(&[tv(), dp], false, None).unwrap();
        assert_eq!(p.outs, vec![(2, 21), (4, 40)]);
        assert_eq!((p.w, p.h), (1920, 1080));
    }

    #[test]
    fn nothing_connected_means_no_plan() {
        assert_eq!(plan(&[out(1, "eDP", false, vec![], None)], false, None), None);
        assert_eq!(plan(&[], false, None), None);
    }

    #[test]
    fn internal_connectors_and_the_lid_file_are_recognised() {
        assert!(is_internal("eDP-1") && is_internal("LVDS-1") && is_internal("eDP"));
        assert!(!is_internal("HDMI-A-0") && !is_internal("DP-2"));
        assert!(parse_lid("state:      closed\n"));
        assert!(!parse_lid("state:      open\n"));
    }

    fn tv4k() -> Out {
        let modes = vec![m(60, 3840, 2160, 60.0), m(61, 3840, 2160, 30.0), m(62, 1920, 1080, 120.0), m(63, 1920, 1080, 60.0), m(64, 1920, 1080, 59.94), m(65, 1280, 720, 60.0), m(66, 720, 480, 59.94)];
        out(6, "HDMI-A-0", true, modes, Some(60))
    }
    fn want(s: &str) -> Option<Want> {
        Want::parse(s)
    }

    #[test]
    fn a_chosen_size_wins_over_the_tvs_own_4k() {
        let p = plan(&[tv4k()], false, want("1920x1080")).unwrap();
        assert_eq!((p.w, p.h, p.outs), (1920, 1080, vec![(6, 63)])); // 60 Hz, not the 120 Hz listed first
        assert_eq!(plan(&[tv4k()], false, None).unwrap().outs, vec![(6, 60)]);
    }

    #[test]
    fn a_chosen_rate_picks_the_closest_mode() {
        assert_eq!(plan(&[tv4k()], false, want("1920x1080@59.94")).unwrap().outs, vec![(6, 64)]);
        assert_eq!(plan(&[tv4k()], false, want("1920x1080@120")).unwrap().outs, vec![(6, 62)]);
        assert_eq!(plan(&[tv4k()], false, want("3840x2160@30")).unwrap().outs, vec![(6, 61)]);
        // a rate this TV does not have (saved with another one): the nearest
        assert_eq!(plan(&[tv4k()], false, want("1920x1080@100")).unwrap().outs, vec![(6, 62)]);
    }

    #[test]
    fn a_chosen_size_the_screen_lacks_falls_back_to_automatic() {
        let p = plan(&[tv4k()], false, want("2560x1440")).unwrap();
        assert_eq!(p.outs, vec![(6, 60)]);
        // mirrored: the laptop has no 4K, so the common size is used
        let p = plan(&[laptop(), tv4k()], false, want("3840x2160")).unwrap();
        assert_eq!((p.w, p.h), (1920, 1080));
        let p = plan(&[laptop(), tv4k()], false, want("1280x720")).unwrap();
        assert_eq!(p.outs, vec![(1, 11), (6, 65)]);
    }

    #[test]
    fn choices_are_big_enough_sizes_biggest_first_with_each_rate_once() {
        let c = choices(&[tv4k()], false);
        let shown: Vec<String> = c.iter().map(|&(w, h, hz)| format!("{w}x{h}@{}", hz_text(hz))).collect();
        assert_eq!(shown, ["3840x2160@60", "3840x2160@30", "1920x1080@120", "1920x1080@60", "1920x1080@59.94", "1280x720@60"]);
        // mirrored: only the sizes both have, at the TV's rates
        let c = choices(&[laptop(), tv4k()], false);
        assert!(c.iter().all(|m| (m.0, m.1) != (3840, 2160)) && c.contains(&(1920, 1080, 120.0)));
        assert!(choices(&[], false).is_empty());
    }

    #[test]
    fn saved_modes_are_read_and_written_back_the_same() {
        assert_eq!(want("1920x1080"), Some(Want { w: 1920, h: 1080, hz: None }));
        assert_eq!(want("1920x1080@59.94").unwrap().text(), "1920x1080@59.94");
        assert_eq!(Want { w: 3840, h: 2160, hz: Some(60.0002) }.text(), "3840x2160@60");
        for bad in ["", "auto", "1920", "1920x", "x1080", "0x0", "1920x1080@", "1920x1080@fast", "1920x1080@-60", "99999x1080"] {
            assert_eq!(want(bad), None, "{bad}");
        }
        assert_eq!(hz_text(59.9394), "59.94");
        assert_eq!(hz_text(60.0004), "60");
    }

    #[test]
    fn an_unchanged_layout_is_not_applied_again() {
        let p = Plan { w: 1920, h: 1080, outs: vec![(1, 10), (2, 21)], primary: 2 };
        assert!(already(&p, &[(101, 10, 0, 0, vec![1]), (102, 21, 0, 0, vec![2])]));
        assert!(!already(&p, &[(101, 10, 0, 0, vec![1])]));
        assert!(!already(&p, &[(101, 10, 0, 0, vec![1]), (102, 21, 1920, 0, vec![2])]));
    }
}
