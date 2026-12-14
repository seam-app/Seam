//! Sleep, screen lock and session switch on Linux, from `systemd-logind` over the system bus.
//!
//! The engine is told through the same [`EnvironmentSink`] as on the other systems:
//! - `PrepareForSleep` of the login manager: [`InputBlock::System`] before the computer sleeps
//!   and its end after it wakes. A delay lock is held so that the computer waits (for at most the
//!   moment the engine needs) until input held on other computers is let go.
//! - `LockedHint` of this session: [`InputBlock::Lock`] while the screen is locked. The desktop's
//!   own locker sets the hint (GNOME and KDE Plasma do); a locker that does not set it is not
//!   noticed.
//! - `Active` of this session: [`InputBlock::Session`] while another session or a text console
//!   is in front.
//!
//! A computer without `systemd-logind`, or without the system bus, has no watcher: nothing is
//! reported and Seam works as it did before, with the suspend clock ([`crate::uptime_ms`]) as
//! the only sign of a sleep.

use std::collections::HashMap;
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use futures::channel::oneshot;
use futures::future::{self, Either};
use futures::StreamExt;
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue};
use zbus::Connection;

use crate::{EnvironmentSink, InputBlock};

const LOGIN: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

type Changed = (String, HashMap<String, OwnedValue>, Vec<String>);

/// Running for as long as it is kept. Dropping it ends the watcher thread.
pub(crate) struct SessionWatch {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl SessionWatch {
    /// `None` when this computer has no login manager to ask.
    pub(crate) fn start(sink: EnvironmentSink) -> Option<Self> {
        let started = futures::executor::block_on(async {
            let conn = Connection::system().await.context("connect to the system bus")?;
            Watcher::new(conn, sink).await
        });
        match started {
            Ok(watcher) => Self::run(watcher),
            Err(error) => {
                tracing::info!(%error, "sleep, lock and session switch are not watched on this computer");
                None
            }
        }
    }

    fn run(watcher: Watcher) -> Option<Self> {
        let (stop, stopped) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("seam-session-watch".into())
            .spawn(move || futures::executor::block_on(watcher.run(stopped)))
            .ok()?;
        Some(Self { stop: Some(stop), thread: Some(thread) })
    }
}

impl Drop for SessionWatch {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

async fn proxy(conn: &Connection, path: &str, interface: &str) -> Result<zbus::Proxy<'static>> {
    Ok(zbus::proxy::Builder::new(conn)
        .destination(LOGIN)?
        .path(path.to_owned())?
        .interface(interface.to_owned())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?)
}

struct Watcher {
    manager: zbus::Proxy<'static>,
    session: zbus::Proxy<'static>,
    session_changes: zbus::Proxy<'static>,
    sink: EnvironmentSink,
    /// Open while Seam asks the computer to wait a moment before it sleeps.
    delay: Option<OwnedFd>,
    locked: bool,
    inactive: bool,
}

impl Watcher {
    async fn new(conn: Connection, sink: EnvironmentSink) -> Result<Self> {
        let manager = proxy(&conn, MANAGER_PATH, MANAGER).await?;
        // The session this process belongs to. A program started by the user's service manager
        // belongs to none; "auto" then names the user's graphical session.
        let path: OwnedObjectPath = match manager.call("GetSessionByPID", &(std::process::id(),)).await {
            Ok(path) => path,
            Err(_) => manager.call("GetSession", &("auto",)).await.context("find this login session")?,
        };
        let session = proxy(&conn, path.as_str(), SESSION).await?;
        let session_changes = proxy(&conn, path.as_str(), PROPERTIES).await?;
        Ok(Self { manager, session, session_changes, sink, delay: None, locked: false, inactive: false })
    }

    async fn take_delay(&mut self) {
        let asked: zbus::Result<OwnedFd> = self
            .manager
            .call("Inhibit", &("sleep", "Seam", "Let go of input held on other computers", "delay"))
            .await;
        self.delay = asked.ok();
    }

    fn set_locked(&mut self, locked: bool) {
        if std::mem::replace(&mut self.locked, locked) != locked {
            (self.sink)(InputBlock::Lock, locked);
        }
    }

    fn set_inactive(&mut self, inactive: bool) {
        if std::mem::replace(&mut self.inactive, inactive) != inactive {
            (self.sink)(InputBlock::Session, inactive);
        }
    }

    async fn read_session(&mut self) {
        if let Ok(locked) = self.session.get_property::<bool>("LockedHint").await {
            self.set_locked(locked);
        }
        if let Ok(active) = self.session.get_property::<bool>("Active").await {
            self.set_inactive(!active);
        }
    }

    async fn run(mut self, stopped: oneshot::Receiver<()>) {
        let (Ok(mut sleeps), Ok(mut changes)) = (
            self.manager.receive_signal("PrepareForSleep").await,
            self.session_changes.receive_signal("PropertiesChanged").await,
        ) else {
            return;
        };
        self.take_delay().await;
        // Only after the subscriptions: a change in between is in the stream, not lost.
        self.read_session().await;
        let mut stopped = stopped;
        loop {
            let event = future::select(sleeps.next(), changes.next());
            let event = match future::select(&mut stopped, event).await {
                Either::Left(_) => return,
                Either::Right((event, _)) => event,
            };
            match event {
                Either::Left((Some(message), _)) => {
                    let Ok(going_to_sleep) = message.body().deserialize::<bool>() else { continue };
                    if going_to_sleep {
                        // The sink waits a moment for the engine; then the computer may sleep.
                        (self.sink)(InputBlock::System, true);
                        self.delay = None;
                    } else {
                        (self.sink)(InputBlock::System, false);
                        self.take_delay().await;
                        self.read_session().await;
                    }
                }
                Either::Right((Some(message), _)) => {
                    let body = message.body();
                    let Ok((interface, changed, invalidated)) = body.deserialize::<Changed>() else { continue };
                    if interface != SESSION {
                        continue;
                    }
                    if let Some(locked) = changed.get("LockedHint").and_then(|v| bool::try_from(v).ok()) {
                        self.set_locked(locked);
                    }
                    if let Some(active) = changed.get("Active").and_then(|v| bool::try_from(v).ok()) {
                        self.set_inactive(!active);
                    }
                    if invalidated.iter().any(|name| name == "LockedHint" || name == "Active") {
                        self.read_session().await;
                    }
                }
                // The bus is gone.
                Either::Left((None, _)) | Either::Right((None, _)) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests;
