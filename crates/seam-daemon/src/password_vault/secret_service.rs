//! The desktop's keyring through the freedesktop Secret Service, on the session bus: GNOME
//! Keyring, KDE's wallet (`ksecretd`) and KeePassXC all serve it.
//!
//! One item holds the password. Its attributes say that it is Seam's and which Space it belongs
//! to; the secret itself is the password as text, so a keyring manager shows it readably.
//!
//! The keyring may be locked, and then the desktop asks the user for the keyring password. That
//! can take as long as the user likes, so nothing here runs on a caller's thread: one worker
//! thread does the work in order, saving and clearing do not wait for it, and reading waits a
//! bounded time. A prompt nobody answers is dismissed after [`PROMPT_WAIT`], and a keyring that
//! does not even report that (it crashed, or hangs) is given up after [`DISMISS_WAIT`] more:
//! every wait in this file has an end, so one stuck keyring cannot hold the worker for ever.
//!
//! The session is opened as `plain`: the secret crosses the session bus unencrypted. That bus is
//! a socket of the same user on the same computer, and any program of that user can ask the
//! keyring for the item anyway, so encrypting the transfer would protect against nobody. What
//! it does not protect against either: a person who runs `dbus-monitor` on their own session
//! while Seam saves or reads the password sees it in that output.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use uuid::Uuid;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zeroize::Zeroizing;

const BUS: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SERVICE: &str = "org.freedesktop.Secret.Service";
const COLLECTION: &str = "org.freedesktop.Secret.Collection";
const ITEM: &str = "org.freedesktop.Secret.Item";
const PROMPT: &str = "org.freedesktop.Secret.Prompt";

const LABEL: &str = "Seam space password";
const APPLICATION: &str = "app.seam.desktop";
const KIND: &str = "space-password";

/// How long an unlock prompt may stay unanswered before Seam dismisses it.
const PROMPT_WAIT: Duration = Duration::from_secs(60);
/// How long the keyring has to report a prompt as closed after Seam dismissed it.
const DISMISS_WAIT: Duration = Duration::from_secs(5);
/// How long one call to the keyring may take. The keyring answers a call at once; what takes
/// long, the person's answer to a prompt, comes later as a signal.
const CALL_WAIT: Duration = Duration::from_secs(20);
/// How long a read waits for the worker: a prompt, and some room.
const LOAD_WAIT: Duration = Duration::from_secs(75);

type Entry = (Uuid, Zeroizing<String>);

enum Job {
    Save(Uuid, Zeroizing<String>),
    Clear,
    Load(mpsc::Sender<Result<Option<Entry>>>),
}

fn worker() -> Result<&'static mpsc::Sender<Job>> {
    static WORKER: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("seam-keyring".into())
                .spawn(move || {
                    for job in rx {
                        match job {
                            Job::Save(space_id, password) => {
                                if let Err(error) = save(space_id, &password) {
                                    tracing::warn!(%error, "could not store the Space password in the keyring");
                                }
                            }
                            Job::Clear => {
                                if let Err(error) = clear() {
                                    tracing::warn!(%error, "could not remove the Space password from the keyring");
                                }
                            }
                            Job::Load(reply) => {
                                let _ = reply.send(load());
                            }
                        }
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
        .ok_or_else(|| anyhow!("the keyring thread could not start"))
}

/// Store the password. Returns at once; a failure is logged, and the caller's copy in memory
/// serves until the app exits.
pub(super) fn save_later(space_id: Uuid, password: &str) -> Result<()> {
    worker()?
        .send(Job::Save(space_id, Zeroizing::new(password.to_string())))
        .map_err(|_| anyhow!("the keyring thread is gone"))
}

/// Remove the password. Returns at once.
pub(super) fn clear_later() -> Result<()> {
    worker()?.send(Job::Clear).map_err(|_| anyhow!("the keyring thread is gone"))
}

/// Read the stored password, after everything queued before it.
pub(super) fn load_waiting() -> Result<Option<Entry>> {
    let (tx, rx) = mpsc::channel();
    worker()?.send(Job::Load(tx)).map_err(|_| anyhow!("the keyring thread is gone"))?;
    rx.recv_timeout(LOAD_WAIT).map_err(|_| anyhow!("the keyring did not answer in time"))?
}

/// A connection for one operation, on which no call waits longer than [`CALL_WAIT`].
fn connect() -> Result<Connection> {
    zbus::blocking::connection::Builder::session()
        .context("no session bus")?
        .method_timeout(CALL_WAIT)
        .build()
        .context("no session bus")
}

fn call<B>(conn: &Connection, path: &str, interface: &str, method: &str, body: &B) -> Result<zbus::Message>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    conn.call_method(Some(BUS), path, Some(interface), method, body)
        .with_context(|| format!("keyring call {method}"))
}

fn open_session(conn: &Connection) -> Result<OwnedObjectPath> {
    let reply = call(conn, SERVICE_PATH, SERVICE, "OpenSession", &("plain", Value::from("")))?;
    let body = reply.body();
    let (_, session): (OwnedValue, OwnedObjectPath) = body.deserialize()?;
    Ok(session)
}

/// Show a prompt of the keyring and wait until it is answered. `/` means there is nothing to ask.
fn settle_prompt(conn: &Connection, prompt: &OwnedObjectPath) -> Result<()> {
    settle_prompt_within(conn, prompt, PROMPT_WAIT, DISMISS_WAIT)
}

fn settle_prompt_within(conn: &Connection, prompt: &OwnedObjectPath, wait: Duration, dismiss_wait: Duration) -> Result<()> {
    if prompt.as_str() == "/" {
        return Ok(());
    }
    let proxy = Proxy::new(conn, BUS, prompt.clone(), PROMPT)?;
    let mut completed = proxy.receive_signal("Completed")?;
    proxy.call_method("Prompt", &"").context("keyring call Prompt")?;

    // Waiting for the signal has no time limit of its own, so a thread of its own does it and
    // this one waits for that thread, with a limit.
    let (answer_tx, answer_rx) = mpsc::channel();
    let waiter = std::thread::Builder::new()
        .name("seam-keyring-prompt".into())
        .spawn(move || {
            let _ = answer_tx.send(completed.next());
        })
        .context("start the thread that waits for the keyring")?;
    let message = match answer_rx.recv_timeout(wait) {
        Ok(message) => message,
        Err(_) => {
            // Nobody answered. A keyring that is alive reports a dismissed prompt as completed.
            let _ = conn.call_method(Some(BUS), prompt.as_str(), Some(PROMPT), "Dismiss", &());
            match answer_rx.recv_timeout(dismiss_wait) {
                Ok(message) => message,
                Err(_) => {
                    // The keyring is gone or stuck. This connection serves this one operation,
                    // so closing it harms nothing and ends the wait of the thread above.
                    let _ = conn.clone().close();
                    bail!("the keyring does not answer");
                }
            }
        }
    };
    let _ = waiter.join();

    let message = message.ok_or_else(|| anyhow!("the keyring went away while it was asking"))?;
    let body = message.body();
    let (dismissed, _): (bool, OwnedValue) = body.deserialize()?;
    if dismissed {
        bail!("the keyring stayed locked");
    }
    Ok(())
}

fn unlock(conn: &Connection, objects: &[OwnedObjectPath]) -> Result<()> {
    let reply = call(conn, SERVICE_PATH, SERVICE, "Unlock", &(objects,))?;
    let body = reply.body();
    let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) = body.deserialize()?;
    settle_prompt(conn, &prompt)
}

/// Seam's items: those that can be read now, and those that are locked.
fn search(conn: &Connection) -> Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>)> {
    let attributes = HashMap::from([("application", APPLICATION), ("kind", KIND)]);
    let reply = call(conn, SERVICE_PATH, SERVICE, "SearchItems", &(attributes,))?;
    let body = reply.body();
    Ok(body.deserialize()?)
}

fn delete(conn: &Connection, item: &OwnedObjectPath) -> Result<()> {
    let reply = call(conn, item.as_str(), ITEM, "Delete", &())?;
    let body = reply.body();
    let prompt: OwnedObjectPath = body.deserialize()?;
    settle_prompt(conn, &prompt)
}

fn clear() -> Result<()> {
    let conn = connect()?;
    let (unlocked, locked) = search(&conn)?;
    for item in unlocked.iter().chain(&locked) {
        delete(&conn, item)?;
    }
    Ok(())
}

fn save(space_id: Uuid, password: &str) -> Result<()> {
    let conn = connect()?;
    let reply = call(&conn, SERVICE_PATH, SERVICE, "ReadAlias", &"default")?;
    let collection: OwnedObjectPath = reply.body().deserialize()?;
    if collection.as_str() == "/" {
        bail!("the keyring has no default collection");
    }
    let locked: bool = Proxy::new(&conn, BUS, collection.clone(), COLLECTION)?.get_property("Locked")?;
    if locked {
        unlock(&conn, std::slice::from_ref(&collection))?;
    }
    // One slot: the item of an earlier Space goes first.
    let (unlocked, still_locked) = search(&conn)?;
    for item in unlocked.iter().chain(&still_locked) {
        delete(&conn, item)?;
    }

    let session = open_session(&conn)?;
    let space = space_id.to_string();
    let attributes = HashMap::from([("application", APPLICATION), ("kind", KIND), ("space", space.as_str())]);
    let properties = HashMap::from([
        ("org.freedesktop.Secret.Item.Label", Value::from(LABEL)),
        ("org.freedesktop.Secret.Item.Attributes", Value::from(attributes)),
    ]);
    let secret = (&session, &[] as &[u8], password.as_bytes(), "text/plain; charset=utf8");
    let reply = call(&conn, collection.as_str(), COLLECTION, "CreateItem", &(properties, secret, true))?;
    let body = reply.body();
    let (_, prompt): (OwnedObjectPath, OwnedObjectPath) = body.deserialize()?;
    settle_prompt(&conn, &prompt)
}

fn load() -> Result<Option<Entry>> {
    let conn = connect()?;
    let (unlocked, locked) = search(&conn)?;
    let item = match (unlocked.first(), locked.first()) {
        (Some(item), _) => item.clone(),
        (None, Some(item)) => {
            unlock(&conn, std::slice::from_ref(item))?;
            item.clone()
        }
        (None, None) => return Ok(None),
    };
    let attributes: HashMap<String, String> =
        Proxy::new(&conn, BUS, item.clone(), ITEM)?.get_property("Attributes")?;
    let Some(space_id) = attributes.get("space").and_then(|id| Uuid::parse_str(id).ok()) else {
        return Ok(None);
    };
    let session = open_session(&conn)?;
    let reply = call(&conn, item.as_str(), ITEM, "GetSecret", &(&session,))?;
    let body = reply.body();
    let (_, _, value, _): (OwnedObjectPath, Vec<u8>, Vec<u8>, String) = body.deserialize()?;
    let value = Zeroizing::new(value);
    let password = std::str::from_utf8(&value).map_err(|_| anyhow!("the stored password is not text"))?;
    Ok(Some((space_id, Zeroizing::new(password.to_string()))))
}

/// How many items of Seam's the keyring holds. For the tests.
#[cfg(test)]
pub(super) fn stored_items() -> Result<usize> {
    let (unlocked, locked) = search(&connect()?)?;
    Ok(unlocked.len() + locked.len())
}

#[cfg(test)]
mod tests;
