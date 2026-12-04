//! Steam monitors its API clients by PID. A host process can initially query
//! a Flatpak Steam, but the client then drops it because its PID is invisible.
//! Run only the Steamworks connection in the running Steam instance.
use std::cell::RefCell;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{Error, ItemState, Page, Persona, Progress, Query, Vote, Workshop, flat::Steam};
const APP: &str = "com.valvesoftware.Steam";

pub fn open() -> Result<Box<dyn Workshop>, Error> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let dir = home.join(".var/app").join(APP);
    let helper = dir.join("data/we-linux/we-linux");
    if !helper.is_file() || client_visible(&home) {
        return Ok(Box::new(Steam::open()?));
    }
    let list = Command::new("flatpak").args(["ps", "--columns=instance,application"]).output();
    let Ok(list) = list else { return Ok(Box::new(Steam::open()?)) };
    if !list.status.success() {
        return Ok(Box::new(Steam::open()?));
    }
    let mut reason = Error::Gone;
    for row in String::from_utf8_lossy(&list.stdout).lines() {
        let mut cols = row.split_whitespace();
        let Some(instance) = cols.next() else { continue };
        if cols.next() != Some(APP) {
            continue;
        }
        match Remote::start(instance, &home, &helper) {
            Ok(client) => return Ok(Box::new(client)),
            Err(Error::Gone) => {}
            Err(e) => reason = e,
        }
    }
    Err(reason)
}

// Steam writes its PID as seen from its own namespace.
fn client_visible(home: &Path) -> bool {
    let pid = std::fs::read_to_string(home.join(".steam/steam.pid"))
        .ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok());
    pid.and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
        .is_some_and(|name| name.trim() == "steam")
}

#[derive(Serialize, Deserialize)]
enum Request {
    Pump,
    Running,
    Query(Query),
    Details(Vec<u64>),
    Subscribe(u64),
    Unsubscribe(u64),
    Download(u64),
    Subscribed,
    Progress(u64),
    Vote(u64),
    SetVote(u64, bool),
    Favorite(u64, bool),
    Persona(u64),
}

fn write_line(out: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")?;
    out.flush()
}

struct Connection {
    child: Child,
    replies: BufReader<ChildStdout>,
}

impl Connection {
    fn read<T: DeserializeOwned>(&mut self) -> Result<T, Error> {
        let mut line = String::new();
        if self.replies.read_line(&mut line).map_err(|_| Error::Gone)? == 0 {
            return Err(Error::Gone);
        }
        serde_json::from_str(&line).map_err(|e| Error::Unavailable(e.to_string()))?
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

struct Remote(RefCell<Connection>);

impl Remote {
    fn start(instance: &str, home: &Path, helper: &Path) -> Result<Self, Error> {
        let mut child = Command::new("flatpak")
            .args(["enter", instance, "env"])
            .arg(format!("HOME={}", home.display()))
            .arg(format!("LANG={}", if crate::lang::russian() { "ru_RU.UTF-8" } else { "C" }))
            .arg(helper)
            .arg("--steam-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Unavailable(e.to_string()))?;
        let replies = BufReader::new(child.stdout.take().unwrap());
        let mut connection = Connection { child, replies };
        connection.read::<()>()?;
        Ok(Self(RefCell::new(connection)))
    }

    fn call<T: DeserializeOwned>(&self, req: Request) -> Result<T, Error> {
        let mut c = self.0.borrow_mut();
        write_line(c.child.stdin.as_mut().ok_or(Error::Gone)?, &req).map_err(|_| Error::Gone)?;
        c.read()
    }
}

pub fn serve() -> io::Result<()> {
    crate::lang::set_russian(crate::lang::system_is_russian());
    let mut out = io::BufWriter::new(io::stdout().lock());
    // Steam also starts auxiliary Flatpak instances. Only use the one in
    // which the Steam client itself is visible.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let session = if client_visible(&home) { Steam::open() } else { Err(Error::Gone) };
    let mut steam = match session {
        Ok(steam) => {
            write_line(&mut out, &Ok::<(), Error>(()))?;
            steam
        }
        Err(error) => return write_line(&mut out, &Err::<(), Error>(error)),
    };
    serve_requests(&mut steam, io::stdin().lock(), &mut out)
}

fn serve_requests(steam: &mut impl Workshop, input: impl BufRead, out: &mut impl Write) -> io::Result<()> {
    for line in input.lines() {
        match serde_json::from_str::<Request>(&line?)? {
            Request::Pump => {
                steam.pump();
                write_line(out, &Ok::<_, Error>(()))?;
            }
            Request::Running => write_line(out, &Ok::<_, Error>(steam.running()))?,
            Request::Query(query) => write_line(out, &steam.query(&query))?,
            Request::Details(ids) => write_line(out, &steam.details(&ids))?,
            Request::Subscribe(id) => write_line(out, &steam.subscribe(id))?,
            Request::Unsubscribe(id) => write_line(out, &steam.unsubscribe(id))?,
            Request::Download(id) => write_line(out, &Ok::<_, Error>(steam.download(id)))?,
            Request::Subscribed => write_line(out, &Ok::<_, Error>(steam.subscribed()))?,
            Request::Progress(id) => write_line(out, &Ok::<_, Error>(steam.progress(id)))?,
            Request::Vote(id) => write_line(out, &steam.vote(id))?,
            Request::SetVote(id, up) => write_line(out, &steam.set_vote(id, up))?,
            Request::Favorite(id, on) => write_line(out, &steam.set_favorite(id, on))?,
            Request::Persona(id) => write_line(out, &Ok::<_, Error>(steam.persona(id)))?,
        }
    }
    Ok(())
}

impl Workshop for Remote {
    fn pump(&mut self) {
        let _ = self.call::<()>(Request::Pump);
    }
    fn running(&self) -> bool {
        self.call(Request::Running).unwrap_or_default()
    }
    fn query(&mut self, query: &Query) -> Result<Page, Error> {
        self.call(Request::Query(query.clone()))
    }
    fn details(&mut self, ids: &[u64]) -> Result<Page, Error> {
        self.call(Request::Details(ids.to_vec()))
    }
    fn subscribe(&mut self, id: u64) -> Result<(), Error> {
        self.call(Request::Subscribe(id))
    }
    fn unsubscribe(&mut self, id: u64) -> Result<(), Error> {
        self.call(Request::Unsubscribe(id))
    }
    fn download(&mut self, id: u64) -> bool {
        self.call(Request::Download(id)).unwrap_or_default()
    }
    fn subscribed(&self) -> Vec<(u64, ItemState)> {
        self.call(Request::Subscribed).unwrap_or_default()
    }
    fn progress(&self, id: u64) -> Progress {
        self.call(Request::Progress(id)).unwrap_or_default()
    }
    fn vote(&mut self, id: u64) -> Result<Vote, Error> {
        self.call(Request::Vote(id))
    }
    fn set_vote(&mut self, id: u64, up: bool) -> Result<(), Error> {
        self.call(Request::SetVote(id, up))
    }
    fn set_favorite(&mut self, id: u64, on: bool) -> Result<(), Error> {
        self.call(Request::Favorite(id, on))
    }
    fn persona(&mut self, id: u64) -> Option<Persona> {
        self.call(Request::Persona(id)).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steam::fake::{Fake, World};
    use std::rc::Rc;

    #[test]
    fn a_refused_command_leaves_the_next_reply_in_sync() {
        let world = Rc::new(RefCell::new(World { running: true, ..World::default() }));
        world.borrow_mut().refuse.insert(10, Error::Refused(15));
        let mut steam = Fake::open(&world).unwrap();
        let mut commands = Vec::new();
        write_line(&mut commands, &Request::Subscribe(10)).unwrap();
        write_line(&mut commands, &Request::Running).unwrap();
        let mut replies = Vec::new();
        serve_requests(&mut steam, commands.as_slice(), &mut replies).unwrap();
        let mut lines = replies.lines().map(Result::unwrap);
        assert_eq!(
            serde_json::from_str::<Result<(), Error>>(&lines.next().unwrap()).unwrap(),
            Err(Error::Refused(15))
        );
        assert_eq!(serde_json::from_str::<Result<bool, Error>>(&lines.next().unwrap()).unwrap(), Ok(true));
        assert!(lines.next().is_none());
        assert_eq!(world.borrow().calls, ["subscribe 10"]);
    }
}
