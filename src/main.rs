use evdev::{AttributeSet, Device, EventType, InputEvent, Key, uinput::VirtualDeviceBuilder};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

// Every key event is held back this long so a burst can be spotted before it is forwarded.
// A burst can arrive in chunks about 10 ms apart, so this needs to stay well above 10 ms.
const WINDOW: Duration = Duration::from_millis(30);
// This many distinct keys from the same physical row inside WINDOW count as a misfire burst.
const ROW_LIMIT: usize = 3;

// Physical rows of the keyboard. Modifiers and any key not listed here are never counted
// or dropped, so shortcuts such as Ctrl+Shift+Alt+T pass through untouched.
const NUMBER_ROW: &[Key] = &[
    Key::KEY_1, Key::KEY_2, Key::KEY_3, Key::KEY_4, Key::KEY_5,
    Key::KEY_6, Key::KEY_7, Key::KEY_8, Key::KEY_9, Key::KEY_0,
    Key::KEY_MINUS, Key::KEY_EQUAL,
];
const TOP_ROW: &[Key] = &[
    Key::KEY_Q, Key::KEY_W, Key::KEY_E, Key::KEY_R, Key::KEY_T,
    Key::KEY_Y, Key::KEY_U, Key::KEY_I, Key::KEY_O, Key::KEY_P,
    Key::KEY_LEFTBRACE, Key::KEY_RIGHTBRACE,
];
const HOME_ROW: &[Key] = &[
    Key::KEY_A, Key::KEY_S, Key::KEY_D, Key::KEY_F, Key::KEY_G,
    Key::KEY_H, Key::KEY_J, Key::KEY_K, Key::KEY_L,
    Key::KEY_SEMICOLON, Key::KEY_APOSTROPHE,
];
const BOTTOM_ROW: &[Key] = &[
    Key::KEY_Z, Key::KEY_X, Key::KEY_C, Key::KEY_V, Key::KEY_B,
    Key::KEY_N, Key::KEY_M, Key::KEY_COMMA, Key::KEY_DOT, Key::KEY_SLASH,
    Key::KEY_SPACE,
];

// (keys in the row, keys that can be the real press when that row misfires)
const ROWS: [(&[Key], &[Key]); 4] = [
    (NUMBER_ROW, &[Key::KEY_5]),
    (TOP_ROW, &[Key::KEY_T]),
    (HOME_ROW, &[Key::KEY_G]),
    (BOTTOM_ROW, &[Key::KEY_V, Key::KEY_SPACE]),
];

fn row_index(code: u16) -> Option<usize> {
    ROWS.iter()
        .position(|(keys, _)| keys.iter().any(|k| k.code() == code))
}

fn is_trigger(row: usize, code: u16) -> bool {
    ROWS[row].1.iter().any(|k| k.code() == code)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths: Vec<String> = env::args().skip(1).collect();
    if paths.is_empty() {
        eprintln!("usage: sudo keyboard-k552 <device> [<device> ...]");
        eprintln!("  e.g. sudo keyboard-k552 /dev/input/by-id/usb-Evision_RGB_Keyboard-event-kbd /dev/input/event24 /dev/input/by-id/usb-Evision_RGB_Keyboard-if01-event-kbd");
        std::process::exit(1);
    }

    // Open every interface of the keyboard and collect the union of their keys.
    let mut devices = Vec::new();
    let mut all_keys = AttributeSet::<Key>::new();
    for p in &paths {
        let dev = Device::open(p).map_err(|e| format!("open {p}: {e}"))?;
        if let Some(keys) = dev.supported_keys() {
            for k in keys.iter() {
                all_keys.insert(k);
            }
        }
        devices.push(dev);
    }

    let mut vdev = VirtualDeviceBuilder::new()
        .and_then(|b| b.name("k552_filtered").with_keys(&all_keys))
        .and_then(|b| b.build())
        .map_err(|e| format!("create virtual keyboard (uinput): {e}"))?;

    // One reader thread per interface, all feeding the same channel.
    let (tx, rx) = channel::<(InputEvent, Instant)>();
    for (p, mut dev) in paths.iter().zip(devices) {
        dev.grab().map_err(|e| format!("grab {p}: {e}"))?;
        let tx = tx.clone();
        thread::spawn(move || {
            loop {
                match dev.fetch_events() {
                    Ok(events) => {
                        for ev in events {
                            if ev.event_type() == EventType::KEY {
                                if tx.send((ev, Instant::now())).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Err(_) => return,
                }
            }
        });
    }
    drop(tx);

    println!("filtering {} interfaces, press Ctrl+C to stop", paths.len());

    let mut pending: VecDeque<(InputEvent, Instant)> = VecDeque::new();
    // Keys whose press was dropped, so their release and repeats are dropped too.
    let mut dropped: HashSet<u16> = HashSet::new();
    // Rows that already picked their real key: row index -> when that burst ends.
    let mut settled: HashMap<usize, Instant> = HashMap::new();

    loop {
        let timeout = match pending.front() {
            Some((_, t)) => WINDOW.saturating_sub(t.elapsed()),
            None => Duration::from_secs(3600),
        };

        match rx.recv_timeout(timeout) {
            Ok((ev, t)) => {
                let code = ev.code();
                let is_down = ev.value() == 1;
                let row = if is_down { row_index(code) } else { None };

                match row {
                    Some(r) if settled.get(&r).is_some_and(|until| t < *until) => {
                        // Late part of a burst whose real key was already chosen.
                        dropped.insert(code);
                    }
                    Some(r) => {
                        pending.push_back((ev, t));

                        // Distinct keys of this row pressed inside the window, earliest first.
                        let mut recent: Vec<u16> = pending
                            .iter()
                            .filter(|(e, pt)| {
                                e.value() == 1
                                    && row_index(e.code()) == Some(r)
                                    && t.duration_since(*pt) <= WINDOW
                            })
                            .map(|(e, _)| e.code())
                            .collect();
                        let mut seen = HashSet::new();
                        recent.retain(|c| seen.insert(*c));

                        if recent.len() >= ROW_LIMIT {
                            let names: Vec<Key> = recent.iter().map(|c| Key::new(*c)).collect();
                            match recent.iter().copied().find(|c| is_trigger(r, *c)) {
                                Some(keep) => {
                                    eprintln!("burst on row {r}: {:?} keeping {:?}", names, Key::new(keep));
                                    for c in recent {
                                        if c != keep {
                                            dropped.insert(c);
                                        }
                                    }
                                    settled.insert(r, t + WINDOW);
                                }
                                None => {
                                    // Never drop real presses when the trigger is unknown.
                                    eprintln!("burst on row {r}: {:?} has no trigger key, passing through", names);
                                }
                            }
                        }
                    }
                    None => pending.push_back((ev, t)),
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // Forward everything that has waited long enough and was not marked as junk.
        while let Some((_, t)) = pending.front() {
            if t.elapsed() < WINDOW {
                break;
            }
            let (ev, _) = pending.pop_front().unwrap();
            let code = ev.code();

            if dropped.contains(&code) {
                if ev.value() == 0 {
                    dropped.remove(&code);
                }
                continue;
            }
            // emit adds the closing SYN_REPORT by itself.
            vdev.emit(&[ev])?;
        }
    }

    Ok(())
}
