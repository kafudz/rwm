//! The built-in notification server: owns `org.freedesktop.Notifications` on
//! the session bus, so `notify-send` and every libnotify application work
//! without a separate daemon. It runs as `rwm --notifications`, a child of
//! the window manager with its own X connection.

mod cards;
mod dbus;
mod events;
mod store;

use std::time::Instant;

use anyhow::Result;
use rustix::event::{poll, PollFd, PollFlags, Timespec};

use self::cards::{Cards, Click};
use self::dbus::{Connection, Message, Reader, Writer};
use self::events::Monitor;
use self::store::{Request, Store, Urgency};

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

// RequestName flags: let another server take over, take over from one that
// allows it (the previous rwm after a restart), and never wait in line.
const NAME_FLAGS: u32 = 1 | 2 | 4;
const PRIMARY_OWNER: u32 = 1;
const ALREADY_OWNER: u32 = 4;

const INTROSPECTION: &str = r#"<node>
<interface name="org.freedesktop.Notifications">
<method name="Notify"><arg type="s" direction="in"/><arg type="u" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="as" direction="in"/><arg type="a{sv}" direction="in"/><arg type="i" direction="in"/><arg type="u" direction="out"/></method>
<method name="CloseNotification"><arg type="u" direction="in"/></method>
<method name="GetCapabilities"><arg type="as" direction="out"/></method>
<method name="GetServerInformation"><arg type="s" direction="out"/><arg type="s" direction="out"/><arg type="s" direction="out"/><arg type="s" direction="out"/></method>
<signal name="NotificationClosed"><arg type="u"/><arg type="u"/></signal>
<signal name="ActionInvoked"><arg type="u"/><arg type="s"/></signal>
</interface>
</node>"#;

/// Serve notifications until the session bus or X goes away, or another
/// server takes over. Returns at once if one is already running.
pub fn run() -> Result<()> {
    crate::menu::exit_when_orphaned();
    let mut bus = Connection::session()?;
    let mut body = Writer::default();
    body.string(NAME);
    body.u32(NAME_FLAGS);
    let mut request = Message::method_call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "RequestName",
    )
    .with_body("su", body);
    request.flags = 0;
    let owner = bus.call(&request)?.reader().u32()?;
    if owner != PRIMARY_OWNER && owner != ALREADY_OWNER {
        tracing::info!("another notification server is running; leaving it in charge");
        return forward_events(bus);
    }

    let mut cards = Cards::new()?;
    let mut store = Store::default();
    let mut monitor = Monitor::new();
    loop {
        let mut changed = false;
        while let Some(message) = bus.next_message()? {
            if message.sender == "org.freedesktop.DBus" && message.member == "NameLost" {
                if message.reader().string()? == NAME {
                    return Ok(());
                }
                continue;
            }
            if message.kind == dbus::METHOD_CALL {
                changed |= handle_call(&mut bus, &mut store, &message)?;
            }
        }
        for request in monitor.poll(Instant::now()) {
            let (_, dropped) = store.notify(request);
            for id in dropped {
                closed_signal(&mut bus, id, store::UNDEFINED)?;
            }
            changed = true;
        }
        for click in cards.events()? {
            changed |= !matches!(click, Click::Hover(..));
            match click {
                Click::Hover(id, held) => store.hold(id, held, Instant::now()),
                Click::Dismiss(id) => close(&mut bus, &mut store, id, store::DISMISSED)?,
                Click::Action(id, key) => {
                    let mut body = Writer::default();
                    body.u32(id);
                    body.string(&key);
                    bus.send(&Message::signal(PATH, NAME, "ActionInvoked").with_body("us", body))?;
                    if store.get(id).is_some_and(|n| !n.request.resident) {
                        close(&mut bus, &mut store, id, store::DISMISSED)?;
                    }
                }
            }
        }
        for id in store.expire(Instant::now()) {
            closed_signal(&mut bus, id, store::EXPIRED)?;
            changed = true;
        }
        if changed {
            cards.sync(&store.visible(Instant::now()))?;
        }

        let wake = store
            .next_deadline()
            .map_or(monitor.next, |d| d.min(monitor.next));
        let timeout = until(wake);
        // Events already read into x11rb's buffer would not wake the poll.
        if cards.has_queued()? {
            continue;
        }
        let x = cards.stream();
        let mut fds = [
            PollFd::new(&bus.stream, PollFlags::IN),
            PollFd::new(&x, PollFlags::IN),
        ];
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
        if !fds[0].revents().is_empty() {
            bus.fill()?;
        }
    }
}

fn until(wake: Instant) -> Timespec {
    let left = wake.saturating_duration_since(Instant::now());
    Timespec {
        tv_sec: left.as_secs().min(3600) as i64,
        tv_nsec: left.subsec_nanos().into(),
    }
}

/// Another daemon draws the notifications: send rwm's own events to it.
fn forward_events(mut bus: Connection) -> Result<()> {
    let mut monitor = Monitor::new();
    loop {
        for request in monitor.poll(Instant::now()) {
            bus.send(&notify_call(&request))?;
        }
        while bus.next_message()?.is_some() {}
        let mut fds = [PollFd::new(&bus.stream, PollFlags::IN)];
        match poll(&mut fds, Some(&until(monitor.next))) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
        if !fds[0].revents().is_empty() {
            bus.fill()?;
        }
    }
}

fn notify_call(request: &Request) -> Message {
    let mut body = Writer::default();
    body.string(&request.app_name);
    body.u32(request.replaces_id);
    body.string("");
    body.string(&request.summary);
    body.string(&request.body);
    body.array(4, |_| {});
    body.array(8, |w| {
        w.pad(8);
        w.string("urgency");
        w.signature("y");
        w.u8(match request.urgency {
            Urgency::Low => 0,
            Urgency::Normal => 1,
            Urgency::Critical => 2,
        });
    });
    body.u32(request.timeout as u32);
    Message::method_call(NAME, PATH, NAME, "Notify").with_body("susssasa{sv}i", body)
}

fn closed_signal(bus: &mut Connection, id: u32, reason: u32) -> Result<()> {
    let mut body = Writer::default();
    body.u32(id);
    body.u32(reason);
    bus.send(&Message::signal(PATH, NAME, "NotificationClosed").with_body("uu", body))?;
    Ok(())
}

fn close(bus: &mut Connection, store: &mut Store, id: u32, reason: u32) -> Result<()> {
    if store.close(id).is_some() {
        closed_signal(bus, id, reason)?;
    }
    Ok(())
}

fn parse_notify(r: &mut Reader<'_>) -> Result<Request> {
    let mut request = Request {
        app_name: r.string()?,
        replaces_id: r.u32()?,
        ..Request::default()
    };
    let _icon = r.string()?;
    request.summary = r.string()?;
    request.body = r.string()?;
    let mut actions = Vec::new();
    r.array(4, |r| {
        actions.push(r.string()?);
        Ok(())
    })?;
    let mut actions = actions.into_iter();
    while let (Some(key), Some(label)) = (actions.next(), actions.next()) {
        request.actions.push((key, label));
    }
    r.array(8, |r| {
        r.pad(8)?;
        let key = r.string()?;
        let kind = r.signature()?;
        match (key.as_str(), kind.as_str()) {
            ("urgency", "y") => {
                request.urgency = match r.u8()? {
                    0 => Urgency::Low,
                    2 => Urgency::Critical,
                    _ => Urgency::Normal,
                };
            }
            ("resident", "b") => request.resident = r.u32()? != 0,
            _ => {
                r.skip(kind.as_bytes(), 0)?;
            }
        }
        Ok(())
    })?;
    request.timeout = r.u32()? as i32;
    Ok(request)
}

/// Answer one method call. Returns whether the cards need updating.
fn handle_call(bus: &mut Connection, store: &mut Store, call: &Message) -> Result<bool> {
    let mut body = Writer::default();
    let mut changed = false;
    let invalid = |bus: &mut Connection| {
        bus.send(&Message::error_reply(
            call,
            "org.freedesktop.DBus.Error.InvalidArgs",
            "malformed arguments",
        ))
    };
    let signature = match (call.interface.as_str(), call.member.as_str()) {
        (NAME | "", "Notify") => {
            let parsed = (call.signature == "susssasa{sv}i")
                .then(|| parse_notify(&mut call.reader()).ok())
                .flatten();
            let Some(request) = parsed else {
                invalid(bus)?;
                return Ok(false);
            };
            let (id, dropped) = store.notify(request);
            for old in dropped {
                closed_signal(bus, old, store::UNDEFINED)?;
            }
            body.u32(id);
            changed = true;
            "u"
        }
        (NAME | "", "CloseNotification") => {
            let Ok(id) = call.reader().u32() else {
                invalid(bus)?;
                return Ok(false);
            };
            changed = store.get(id).is_some();
            close(bus, store, id, store::CLOSED)?;
            ""
        }
        (NAME | "", "GetCapabilities") => {
            body.array(4, |w| {
                w.string("body");
                w.string("actions");
            });
            "as"
        }
        (NAME | "", "GetServerInformation") => {
            for value in ["rwm", "rwm", env!("CARGO_PKG_VERSION"), "1.2"] {
                body.string(value);
            }
            "ssss"
        }
        ("org.freedesktop.DBus.Peer", "Ping") => "",
        ("org.freedesktop.DBus.Introspectable", "Introspect") => {
            body.string(INTROSPECTION);
            "s"
        }
        _ => {
            bus.send(&Message::error_reply(
                call,
                "org.freedesktop.DBus.Error.UnknownMethod",
                "unknown method",
            ))?;
            return Ok(false);
        }
    };
    if call.flags & dbus::NO_REPLY_EXPECTED == 0 {
        bus.send(&Message::reply_to(call).with_body(signature, body))?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forwarded_event_reads_back_as_it_was_sent() {
        let request = Request {
            app_name: "rwm".into(),
            replaces_id: 5,
            summary: "Charger connected".into(),
            body: "Battery 40%".into(),
            urgency: Urgency::Critical,
            timeout: -1,
            ..Request::default()
        };
        let call = notify_call(&request);
        assert_eq!(parse_notify(&mut call.reader()).unwrap(), request);
    }
}
