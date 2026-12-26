//! Two-way sync of an account's calendars: the queue of the phone's
//! changes goes up first (to the calendars that are still there), then what
//! changed on the server comes down.
//!
//! Three rules hold everywhere: a change made on the phone is dropped only
//! when the server has it, or has something newer that was read; nothing on
//! the server is overwritten or deleted unless it is the version the change
//! was made on; an event leaves the phone only when the server says so.
//!
//! Runs in the background. The store lives on the interface thread, so
//! every look at it goes through `Desk::with`, never held during network or
//! disk work. No interface code here: see `ctl_caldav`.

use crate::calcache::{self, Item};
use crate::caldav::{self, Known, RemoteCal, SyncIn};
use crate::dav::{join, request, DavError, Http, Resp};
use crate::i18n::{tr, trf};
use crate::ics::{self, IcsEvent};
use crate::store::{Account, AccountCal, Event, Move, Pending, Store};
use chrono::{Duration, NaiveDate, NaiveTime};
use std::collections::{BTreeSet, HashSet};
use std::hash::{Hash, Hasher};

/// The phone, as the sync sees it
pub trait Desk {
    /// Runs `f` on the store, where the store lives. None: the shell is
    /// closing, stop
    fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut Store) -> R + Send + 'static) -> Option<R>;
    /// False when the screen went off or the Network permission was taken
    /// away: stop before the next request
    fn go_on(&self) -> bool;
    /// False without the Calendar app or its permission: then a calendar
    /// that is being read stops between two requests too. When only the
    /// screen went off it is read to its end, or a big one never would be
    fn allowed(&self) -> bool {
        true
    }
    /// `calcache`, for one calendar
    fn load(&self, cal: &str) -> Option<Vec<Item>>;
    fn save(&self, cal: &str, items: &[Item]) -> bool;
    fn forget(&self, cals: &[String]);
    /// The events changed: draw them again
    fn show(&self);
}

/// The server, for as long as the user lets the Calendar talk to it
struct Allowed<'a, D: Desk>(&'a dyn Http, &'a D);

impl<D: Desk> Http for Allowed<'_, D> {
    fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> Result<Resp, String> {
        if self.1.allowed() { self.0.send(method, url, headers, body) } else { Err("not allowed any more".into()) }
    }
    fn auth(&self) -> Option<String> {
        self.0.auth()
    }
    fn site(&self) -> Option<String> {
        self.0.site()
    }
}

/// "delete" in `Pending::sent`
const DELETE: &str = "delete";

fn is_delete(p: &Pending) -> bool {
    p.op == "delete"
}

/// The words for an error, for the user
pub fn error_text(e: &DavError) -> String {
    match e {
        DavError::Auth => tr("Wrong username or password"),
        DavError::NeedsHttps => tr("This server needs https://"),
        DavError::NotFound => tr("No calendars found at this address"),
        DavError::Full => tr("The server is full"),
        // Net is also an answer nobody can read, or one that stopped halfway
        DavError::Net(why) if no_network(why) => tr("No network"),
        DavError::Net(_) | DavError::TooBig | DavError::Status(_) => tr("The server did not answer"),
    }
}

/// ureq's words for "never got through" (`ureq::ErrorKind`)
fn no_network(why: &str) -> bool {
    matches!(why, "Dns Failed" | "Connection Failed")
}

// ---- one change up ----

#[derive(Debug, Clone, PartialEq)]
pub enum Upload {
    /// The new etag; empty when the server did not give one (always, for a delete)
    Done { etag: String },
    /// 412: not the version the change was made on
    Conflict,
    /// 404, 410
    Gone,
    Auth,
    /// The server does not want this change
    Refused(u16),
    Full,
    /// Not now: keep it, try at the next sync
    Retry(DavError),
}

/// An etag good for `If-Match`: a weak one is none
fn strong(etag: &str) -> &str {
    if etag.starts_with("W/") { "" } else { etag }
}

/// Which version of the event `uid` is in `raw`, what the user sees of it,
/// and after the last `#` what they do not see (`ics::unseen`, as a number:
/// if it ever comes out different, an event is kept, not lost). The version
/// alone is not enough: some apps change an event and leave its number and
/// stamp alone. Empty: not there
fn ident(raw: &str, uid: &str) -> String {
    let Some(v) = ics::version(raw, uid) else { return String::new() };
    let mut h = std::hash::DefaultHasher::new();
    ics::unseen(raw, uid).hash(&mut h);
    format!("{v}{}#{:x}", seen(raw, uid).unwrap_or_default(), h.finish())
}

/// An `ident` without the part nobody sees: an edit leaves that as it is
fn visible(ident: &str) -> &str {
    ident.rsplit_once('#').map_or(ident, |x| x.0)
}

/// What the user sees of the single event `uid`, to compare
fn seen(raw: &str, uid: &str) -> Option<String> {
    let e = single(raw, uid)?;
    Some(format!("={:?}", (e.date, e.time, e.end, e.all_day, e.title, e.place, e.alarm.unwrap_or(0))))
}

/// Sends one change. A put goes with `If-None-Match: *` when new, else
/// with `If-Match`. One with no etag was compared with the server's copy
/// just before (`Run::send`), and must at least still be there
pub fn upload(http: &dyn Http, cal_url: &str, p: &Pending) -> Upload {
    let url = join(cal_url, &p.href);
    let etag = strong(&p.etag_seen);
    let known = !etag.is_empty();
    let etag = if etag.starts_with('"') { etag.to_string() } else { format!("\"{etag}\"") };
    let r = if is_delete(p) {
        let h = [("If-Match", etag.as_str())];
        request(http, "DELETE", &url, None, "", if known { &h } else { &[] })
    } else {
        let when = match (p.is_new, known) {
            (true, _) => ("If-None-Match", "*"),
            (false, true) => ("If-Match", etag.as_str()),
            (false, false) => ("If-Match", "*"),
        };
        // a text that came inside XML has lost its CRs; iCalendar wants them
        let body = p.body.replace("\r\n", "\n").replace('\n', "\r\n");
        request(http, "PUT", &url, None, &body, &[("Content-Type", "text/calendar; charset=utf-8"), when])
    };
    let path = |u: &str| url::Url::parse(u).map(|u| u.path().to_string()).unwrap_or_default();
    match r {
        // sent on to a sign-in page, which says 200 to anything
        Ok((at, r)) if r.etag.is_empty() && path(&at) != path(&url) => Upload::Retry(DavError::Status(302)),
        Ok((_, r)) => Upload::Done { etag: strong(&r.etag).to_string() },
        // saved; only the answer's text was too long
        Err(DavError::TooBig) => Upload::Done { etag: String::new() },
        Err(DavError::Auth) => Upload::Auth,
        Err(DavError::NotFound | DavError::Status(410)) => Upload::Gone,
        Err(DavError::Full) => Upload::Full,
        Err(DavError::Status(412)) => Upload::Conflict,
        Err(e @ DavError::Status(..=399 | 408 | 423 | 425 | 429 | 500..)) => Upload::Retry(e),
        Err(DavError::Status(s)) => Upload::Refused(s),
        Err(e @ (DavError::NeedsHttps | DavError::Net(_))) => Upload::Retry(e),
    }
}

/// What to do after an answer
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Next {
    pub toast: Option<String>,
    pub step: Step,
    /// Accounts with a held delete that can go now
    pub more: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Step {
    /// On to the next change
    #[default]
    Go,
    /// Send this one again: it was changed in the queue
    Again,
    /// Read the server's copy of its href, then `settle`. Nothing was
    /// dropped yet
    Read(Why),
    /// Dropped: the server's copy of its href is to be fetched
    Fetch,
    /// It did not work this time: it stays in the queue. Whether the
    /// others are still sent depends on the error (`Run::trouble`)
    Keep(DavError),
}

/// Why the server's copy is needed
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Why {
    /// 412
    Changed,
    /// 404 on an edit
    Missing,
    /// an edit of a version we have no etag for, not sent yet
    Check,
}

fn say(text: String) -> Next {
    Next { toast: Some(text), ..Default::default() }
}

/// The change waiting for the same resource (a newer one than `item`)
fn newer<'a>(s: &'a mut Store, item: &Pending) -> Option<&'a mut Pending> {
    s.data.pending.iter_mut().find(|p| p.cal == item.cal && p.href == item.href)
}

fn is_waiting(s: &Store, seq: i64) -> bool {
    s.data.pending.iter().any(|p| p.seq == seq)
}

/// The answer to `item` (as it was when sent) into the store. Pure: the
/// caller saves
pub fn decide(s: &mut Store, item: &Pending, up: &Upload) -> Next {
    match up {
        Upload::Done { etag } => done(s, item, etag),
        // deleted already: what we wanted
        Upload::Gone if is_delete(item) => done(s, item, ""),
        // no such calendar any more
        Upload::Gone if item.is_new => refused(s, item),
        Upload::Refused(_) => refused(s, item),
        Upload::Conflict => Next { step: Step::Read(Why::Changed), ..Default::default() },
        Upload::Gone => Next { step: Step::Read(Why::Missing), ..Default::default() },
        Upload::Auth => Next { step: Step::Keep(DavError::Auth), ..Default::default() },
        Upload::Full => Next { step: Step::Keep(DavError::Full), ..Default::default() },
        Upload::Retry(e) => Next { step: Step::Keep(e.clone()), ..Default::default() },
    }
}

fn done(s: &mut Store, item: &Pending, etag: &str) -> Next {
    // the copy of a moved event is there: the old one can go
    let more = if is_delete(item) { Vec::new() } else { s.release_move(&item.cal, &item.href) };
    let next = Next { more, ..Default::default() };
    if s.pending_done(item.seq) {
        return next;
    }
    // changed again while it was being sent: that one goes on from here
    let Some(w) = newer(s, item) else { return next };
    if is_delete(item) {
        if is_delete(w) {
            let seq = w.seq;
            s.pending_done(seq);
            return next;
        }
        as_new(w);
        w.told = false;
    } else {
        w.is_new = false;
        w.told = false;
        w.etag_seen = etag.into();
        if etag.is_empty() {
            // what was sent is how we know our own version; and it is
            // there, so "not found" means somebody deleted it
            w.base = "sent".into();
        } else {
            w.base.clear();
            w.tried = false;
            w.sent.clear();
        }
        // moved away meanwhile: if it comes back, this is in it already
        if let Some(m) = &mut w.moved {
            m.change = None;
        }
    }
    next
}

/// The server has nothing under this address
fn as_new(w: &mut Pending) {
    (w.is_new, w.tried) = (true, false);
    w.etag_seen.clear();
    w.base.clear();
    w.sent.clear();
}

fn cal_name(s: &Store, id: &str) -> String {
    s.data.account_cals.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default()
}

/// A change the server does not take. A new event stays, as the phone's own
fn refused(s: &mut Store, item: &Pending) -> Next {
    if !is_waiting(s, item.seq) {
        return Next::default(); // a newer one goes up by itself
    }
    if let Some(n) = move_back(s, &item.cal, &item.href) {
        return n;
    }
    s.pending_done(item.seq);
    if !item.is_new {
        return Next { toast: Some(trf("“%1” could not be changed on the server.", &[&item.title])), step: Step::Fetch, ..Default::default() };
    }
    let name = cal_name(s, &item.cal);
    to_phone(s, item);
    say(trf("“%1” could not be saved to %2. It is kept on this phone.", &[&item.title, &name]))
}

/// `undo_move`, with the words for it. What waits for the event goes up
/// where it is now
fn move_back(s: &mut Store, cal: &str, href: &str) -> Option<Next> {
    let name = cal_name(s, cal);
    let e = s.undo_move(cal, href)?;
    let more = s.data.account_cals.iter().filter(|c| c.id == e.cal).map(|c| c.account.clone()).collect();
    Some(Next { more, ..say(trf("“%1” could not be moved to %2. It is back in %3.", &[&e.title, &name, &cal_name(s, &e.cal)])) })
}

/// The event of a change becomes the phone's own
fn to_phone(s: &mut Store, item: &Pending) {
    for e in s.data.events.iter_mut().filter(|e| e.cal == item.cal && e.href == item.href) {
        e.cal.clear();
        e.href.clear();
    }
}

/// The server's copy of a change's resource, next to what the phone knows
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    /// Not there. `ours`: our own delete, or it never was
    Nothing { ours: bool },
    /// The version we sent, or the one the change was made on. `body` is
    /// the change made on that very text, `base` its `ident`
    Ours { etag: String, body: String, base: String },
    /// Another event under the same address
    Stranger,
    /// Somebody else's version
    Theirs,
}

/// The one single event `uid` of a resource
fn single(raw: &str, uid: &str) -> Option<IcsEvent> {
    let day = NaiveDate::default();
    let mut v: Vec<IcsEvent> = ics::parse(raw, day, day).events.into_iter().filter(|e| e.uid == uid && !e.repeats && !e.multi_day).collect();
    if v.len() == 1 { v.pop() } else { None }
}

/// `body`'s event written into the server's own text, so that what the
/// server or another app added stays
fn onto(raw: &str, body: &str, uid: &str, zone: &str) -> Option<String> {
    let (was, mut e) = (single(raw, uid)?, single(body, uid)?);
    e.alarm = Some(if e.alarm == was.alarm { ics::KEEP_ALARM } else { e.alarm.unwrap_or(0) });
    ics::patch_event(raw, &e, zone)
}

/// Whose is the server's copy? Only the change itself says so (`base`,
/// `sent`): the phone's file may hold somebody else's version by now
pub fn look(item: &Pending, copy: Option<&(String, String)>, zone: &str) -> Seen {
    let Some((etag, raw)) = copy else {
        let never = item.is_new || (item.etag_seen.is_empty() && item.base.is_empty());
        return Seen::Nothing { ours: never || item.sent.iter().any(|x| x == DELETE) };
    };
    let base = ident(raw, &item.uid);
    if base.is_empty() {
        return if item.is_new { Seen::Stranger } else { Seen::Theirs };
    }
    let etag = etag.clone();
    if is_delete(item) {
        // nothing goes that was not there when the user deleted it
        let ours = item.sent.contains(&base) || item.base == base;
        return if ours { Seen::Ours { etag, body: String::new(), base } } else { Seen::Theirs };
    }
    let ours = item.sent.iter().chain([&item.base]).any(|x| visible(x) == visible(&base));
    // what we sent with the server's own stamp on it, or already what the
    // phone wants to say: no conflict
    let fields = seen(raw, &item.uid);
    let same = fields.as_ref().is_some_and(|f| item.sent.contains(f)) || (fields.is_some() && fields == seen(&item.body, &item.uid));
    match onto(raw, &item.body, &item.uid, zone) {
        Some(body) if ours || same => Seen::Ours { etag, body, base },
        _ => Seen::Theirs,
    }
}

/// After the server's copy was read. `again`: may the change be sent once
/// more in this sync? If not it waits for the next one. Pure, as `decide`
pub fn settle(s: &mut Store, item: &Pending, seen: Seen, why: Why, again: bool) -> Next {
    if !is_waiting(s, item.seq) {
        return Next::default(); // a newer one goes up by itself
    }
    let retry = Next { step: if again { Step::Again } else { Step::Go }, ..Default::default() };
    match seen {
        Seen::Nothing { .. } if is_delete(item) => done(s, item, ""),
        Seen::Nothing { ours: true } => {
            if let Some(w) = newer(s, item) {
                as_new(w);
                // "it is there already", and it is not: nothing we can do.
                // Say so, once
                if item.is_new && !again && !w.told {
                    w.told = true;
                    return say(trf("The server does not take “%1” yet. It is kept on this phone and tried again.", &[&item.title]));
                }
            }
            retry
        }
        Seen::Nothing { ours: false } => {
            s.pending_done(item.seq);
            s.data.events.retain(|e| !(e.cal == item.cal && e.href == item.href));
            say(trf("“%1” was deleted on the server.", &[&item.title]))
        }
        // twice "not found", and it is there: the server does not want it
        Seen::Ours { .. } if why == Why::Missing && !again => {
            s.pending_done(item.seq);
            say(trf("“%1” could not be changed on the server.", &[&item.title]))
        }
        Seen::Ours { etag, body, base } => {
            let mut toast = None;
            if let Some(w) = newer(s, item) {
                w.is_new = false;
                w.etag_seen = etag;
                w.body = body;
                w.base = base;
                // "not that version" twice, and it is: say so, once
                if why == Why::Changed && !again && !w.told {
                    w.told = true;
                    toast = Some(if is_delete(item) { trf("The server does not delete “%1” yet. It is tried again.", &[&item.title]) } else { trf("The server does not take “%1” yet. It is kept on this phone and tried again.", &[&item.title]) });
                }
            }
            // a moved event's copy got there after all
            let more = if is_delete(item) { Vec::new() } else { s.release_move(&item.cal, &item.href) };
            Next { more, toast, ..retry }
        }
        Seen::Stranger => {
            // the address is taken: ours goes under a new one
            let uid = ics::new_uid();
            let base = item.href.rsplit_once('/').map(|x| x.0).unwrap_or_default();
            let href = format!("{base}/{uid}.ics");
            for e in s.data.events.iter_mut().filter(|e| e.cal == item.cal && e.href == item.href) {
                e.href = href.clone();
                e.uid = uid.clone();
            }
            s.follow_move(&item.cal, &item.href, &item.cal, &href);
            if let Some(w) = newer(s, item) {
                w.body = ics::set_uid(&w.body, &w.uid, &uid);
                w.uid = uid;
                w.href = href;
                w.tried = false;
                w.sent.clear();
            }
            retry
        }
        Seen::Theirs => {
            s.pending_done(item.seq);
            // under our own UID: a moved event's copy, changed there since
            let more = if is_delete(item) { Vec::new() } else { s.release_move(&item.cal, &item.href) };
            let text = if why == Why::Missing { "“%1” could not be changed on the server." } else { "“%1” was changed on the server. The server copy is kept." };
            Next { more, ..say(trf(text, &[&item.title])) }
        }
    }
}

// ---- a whole account ----

/// Most events shown from one calendar
fn cap() -> usize {
    crate::ctl_cal::MAX_LINK_EVENTS
}

/// The events of a calendar's window, from the server's texts. Over the
/// cap the ones furthest from today are left out
fn expand(items: &[Item], (from, to): (NaiveDate, NaiveDate), today: NaiveDate) -> Vec<(String, IcsEvent)> {
    let (a, b) = (from.to_string(), to.to_string());
    let mut v: Vec<(String, IcsEvent)> = Vec::new();
    for i in items {
        let Some(raw) = &i.raw else { continue };
        v.extend(ics::parse(raw, from, to).events.into_iter().filter(|e| e.date >= a && e.date <= b).map(|e| (i.href.clone(), e)));
        // not all in memory first: the files say how many
        if v.len() > 4 * cap() {
            ics::nearest(&mut v, cap(), today, |(_, e)| &e.date);
        }
    }
    if v.len() > cap() {
        ics::nearest(&mut v, cap(), today, |(_, e)| &e.date);
    }
    v
}

fn put_item(items: &mut Vec<Item>, new: Item) {
    match items.iter_mut().find(|i| i.href == new.href) {
        Some(i) => *i = new,
        None => items.push(new),
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// What the user has to know about their changes
    pub toasts: Vec<String>,
    /// Also in `Account::error`
    pub error: Option<String>,
    /// Other accounts that have something to send now
    pub more: BTreeSet<String>,
    /// When the next automatic sync may come
    pub next: Pause,
}

/// How a sync ended, for the next one that nobody asks for
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Pause {
    /// Well, or it was only cut short: as usual
    #[default]
    None,
    /// Something waits though nothing failed: not at once again
    Short,
    /// It failed: later and later
    Failed,
    /// The password is wrong: not before the user did something about it
    Password,
}

/// Why one calendar could not be brought up to date
enum Fail {
    Server(DavError),
    /// its file could not be written
    Disk,
}

/// Why a part of the sync ended early
enum End {
    /// The screen is off, the permission is gone or the shell is closing:
    /// nobody's fault, no message
    Quiet,
    /// No use in going on with this account
    Stop(String),
}

struct Run<'a, D: Desk> {
    http: &'a dyn Http,
    desk: &'a D,
    account: &'a str,
    zone: &'a str,
    today: NaiveDate,
    toasts: Vec<String>,
    /// calendars with changes sent or dropped: to draw again in any case
    touched: BTreeSet<String>,
    /// something could not be kept: not a good sync, but not an error
    partial: bool,
    /// the first thing that went wrong without stopping the account
    first: Option<String>,
    /// an answer was cut off: the second time, the connection is gone
    broken: bool,
    /// other accounts with something to send now
    more: BTreeSet<String>,
    /// a change was for a calendar that is not there: list them again
    lost: bool,
    /// when it began (Unix seconds)
    at: i64,
    /// something to draw again
    news: bool,
    /// the server did not take the password
    refused: bool,
}

/// One account, once: the list of calendars, the queue, each calendar.
/// `zone`: the phone's IANA zone. `at`: when it began (Unix seconds)
pub fn run_account<D: Desk>(http: &dyn Http, desk: &D, account: &str, zone: &str, today: NaiveDate, at: i64) -> Outcome {
    let mut r = Run { http, desk, account, zone, today, toasts: Vec::new(), touched: BTreeSet::new(), partial: false, first: None, broken: false, more: BTreeSet::new(), lost: false, at, news: false, refused: false };
    let end = r.all();
    // what the server's copy won is true on the screen as well
    for cal in std::mem::take(&mut r.touched) {
        r.redraw(&cal);
    }
    let (partial, id) = (r.partial, account.to_string());
    r.more.remove(account);
    let error = match end {
        Ok(()) => r.first,
        Err(End::Stop(e)) => Some(e),
        Err(End::Quiet) => return Outcome { toasts: r.toasts, error: None, more: r.more, next: Pause::None },
    };
    let (e, news) = (error.clone(), r.news || !r.toasts.is_empty());
    let waits = desk.with(move |s| {
        // removed in the meantime: nothing to write
        let Some(a) = s.data.accounts.iter_mut().find(|a| a.id == id) else { return false };
        match e {
            Some(e) => a.error = e,
            None if partial => {}
            None => {
                a.error.clear();
                a.last_sync = at;
            }
        }
        s.save();
        let cals: HashSet<&str> = s.data.account_cals.iter().filter(|c| c.account == id).map(|c| c.id.as_str()).collect();
        // one that was sent already, or whose calendar is missing. A newer
        // change has its own turn
        s.data.pending.iter().any(|p| cals.contains(p.cal.as_str()) && p.moved.is_none() && (p.tried || p.told || s.data.account_cals.iter().any(|c| c.id == p.cal && c.missing_since != 0)))
    });
    if news {
        desk.show();
    }
    let next = match &error {
        Some(_) if r.refused => Pause::Password,
        Some(_) => Pause::Failed,
        None if waits == Some(true) || partial => Pause::Short,
        None => Pause::None,
    };
    Outcome { toasts: r.toasts, error, more: r.more, next }
}

/// `run_account`, for data nobody thought of: a panic in it is an error of
/// this account, and the others go on
pub fn run_guarded<D: Desk>(http: &dyn Http, desk: &D, account: &str, zone: &str, today: NaiveDate, at: i64) -> Outcome {
    // nothing is shared with the part that stopped: the store changes in
    // whole steps, on another thread
    let run = std::panic::AssertUnwindSafe(|| run_account(http, desk, account, zone, today, at));
    std::panic::catch_unwind(run).unwrap_or_else(|_| {
        let (id, text) = (account.to_string(), tr("Something in this account could not be read"));
        let e = text.clone();
        desk.with(move |s| {
            if let Some(a) = s.data.accounts.iter_mut().find(|a| a.id == id) {
                a.error = e;
                s.save();
            }
        });
        desk.show();
        Outcome { error: Some(text), next: Pause::Failed, ..Default::default() }
    })
}

impl<D: Desk> Run<'_, D> {
    fn check(&self) -> Result<(), End> {
        if self.desk.go_on() { Ok(()) } else { Err(End::Quiet) }
    }

    fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut Store) -> R + Send + 'static) -> Result<R, End> {
        self.desk.with(f).ok_or(End::Quiet)
    }

    /// Something failed. No connection, a wrong password, a full or busy
    /// server: the rest would fail as well, stop. Anything else is this
    /// one's own trouble: remember it for the account, and go on
    fn trouble(&mut self, e: DavError) -> Result<(), End> {
        let cut = matches!(&e, DavError::Net(w) if w == "Network Error");
        let stop = match &e {
            DavError::Auth | DavError::Full | DavError::NeedsHttps | DavError::Status(429 | 503) => true,
            DavError::Net(w) => no_network(w) || (cut && self.broken),
            _ => false,
        };
        self.broken |= cut;
        self.refused |= e == DavError::Auth;
        // here it is a calendar or an event, not the address of the account
        let text = if e == DavError::NotFound { tr("The server did not answer") } else { error_text(&e) };
        if stop {
            return Err(End::Stop(text));
        }
        self.first.get_or_insert(text);
        Ok(())
    }

    fn tell(&mut self, all: Vec<Next>) {
        for n in all {
            self.toasts.extend(n.toast);
            self.more.extend(n.more);
        }
    }

    fn all(&mut self) -> Result<(), End> {
        // first where to: Nextcloud takes changes for a calendar in its
        // trash too, and they would be gone with it. Without a list to go
        // by, nothing is sent
        self.check()?;
        if self.list_calendars()? {
            self.send_queue()?;
        }
        if self.lost {
            self.check()?;
            self.list_calendars()?;
        }
        let id = self.account.to_string();
        let cals: Vec<(String, bool)> = self.with(move |s| s.data.account_cals.iter().filter(|c| c.account == id && c.missing_since == 0).map(|c| (c.id.clone(), c.shown)).collect())?;
        for (cal, shown) in cals {
            if !shown && !self.touched.contains(&cal) {
                continue;
            }
            self.check()?;
            match self.sync_calendar(&cal)? {
                Ok(()) => {
                    self.touched.remove(&cal);
                }
                Err(Fail::Disk) => {
                    self.first.get_or_insert(tr("The calendar could not be saved on the phone"));
                }
                Err(Fail::Server(e)) => self.trouble(e)?,
            }
        }
        Ok(())
    }

    // -- up --

    fn send_queue(&mut self) -> Result<(), End> {
        let back = self.with(|s| {
            let n = undo_lost_moves(s);
            if !n.is_empty() {
                s.save();
            }
            n
        })?;
        self.tell(back);
        let mut had: HashSet<i64> = HashSet::new();
        loop {
            let (id, not) = (self.account.to_string(), had.clone());
            let next = self.with(move |s| {
                let cals: HashSet<&str> = s.data.account_cals.iter().filter(|c| c.account == id && c.missing_since == 0).map(|c| c.id.as_str()).collect();
                // half a move waits for the other half
                let free = s.data.pending.iter().filter(|p| p.moved.is_none() && !not.contains(&p.seq) && cals.contains(p.cal.as_str()));
                free.min_by_key(|p| p.seq).map(|p| (p.seq, p.cal.clone()))
            })?;
            let Some((seq, cal)) = next else { return Ok(()) };
            had.insert(seq);
            self.touched.insert(cal);
            self.send(seq)?;
        }
    }

    /// One change, with at most one more try after the server's copy was read
    fn send(&mut self, seq: i64) -> Result<(), End> {
        let (mut again, mut checked) = (true, false);
        loop {
            self.check()?;
            let found = self.with(move |s| {
                let p = s.data.pending.iter().find(|p| p.seq == seq)?.clone();
                let url = s.data.account_cals.iter().find(|c| c.id == p.cal)?.href.clone();
                Some((p, url))
            })?;
            // changed or removed since: a newer one has its own turn
            let Some((item, url)) = found else { return Ok(()) };
            // no etag: is it still the version the change was made on? For a
            // delete only if we know which that was
            let known = !is_delete(&item) || !item.base.is_empty() || item.sent.iter().any(|x| x != DELETE);
            let why = if !item.is_new && strong(&item.etag_seen).is_empty() && known && !checked {
                checked = true;
                Why::Check
            } else {
                if !self.mark(&item)? {
                    return Ok(());
                }
                let mut up = self.put_or_delete(&url, &item);
                // "no such calendar" can be a 409 as well (RFC 4918, 9.7.1)
                if up == Upload::Refused(409) {
                    match caldav::read(self.http, &url, &item.href) {
                        Ok(_) => {}
                        Err(DavError::NotFound) => {
                            self.lost = true;
                            return Ok(());
                        }
                        Err(e) => up = Upload::Retry(e),
                    }
                }
                let it = item.clone();
                let next = self.with(move |s| {
                    let n = decide(s, &it, &up);
                    s.save();
                    n
                })?;
                self.toasts.extend(next.toast);
                self.more.extend(next.more);
                match next.step {
                    Step::Read(why) => why,
                    Step::Keep(e) => return self.trouble(e),
                    Step::Fetch => {
                        // only to be sure: the phone's file has the server's
                        // last version, and shows it from now on
                        if let Ok(copy) = caldav::read(self.http, &url, &item.href) {
                            self.keep_copy(&item, copy.as_ref());
                        }
                        self.redraw(&item.cal);
                        return Ok(());
                    }
                    Step::Go | Step::Again => return Ok(()),
                }
            };
            // nothing is dropped before the server's copy is here
            let copy = match caldav::read(self.http, &url, &item.href) {
                Ok(c) => c,
                // the calendar itself is gone: the change waits, and the
                // list of calendars, next, says what is still there
                Err(DavError::NotFound) => {
                    self.lost = true;
                    return Ok(());
                }
                Err(e) => return self.trouble(e),
            };
            let seen = look(&item, copy.as_ref(), self.zone);
            self.keep_copy(&item, copy.as_ref());
            let (more, cal) = (again || why == Why::Check, item.cal.clone());
            let next = self.with(move |s| {
                let n = settle(s, &item, seen, why, more);
                s.save();
                n
            })?;
            self.more.extend(next.more);
            if next.step != Step::Again {
                // the server's version on the screen at once: until then the
                // event cannot be changed (`prepare`)
                if next.toast.is_some() {
                    self.redraw(&cal);
                }
                self.toasts.extend(next.toast);
                return Ok(());
            }
            if why != Why::Check {
                again = false;
            }
        }
    }

    /// On the card before it is sent: "the server may have this". False
    /// when it is no longer waiting
    fn mark(&self, item: &Pending) -> Result<bool, End> {
        let seq = item.seq;
        let what = if is_delete(item) { vec![DELETE.to_string()] } else { [ident(&item.body, &item.uid)].into_iter().filter(|i| !i.is_empty()).chain(seen(&item.body, &item.uid)).collect() };
        self.with(move |s| {
            s.pending_tried(seq);
            let Some(p) = s.data.pending.iter_mut().find(|p| p.seq == seq) else { return false };
            for w in what {
                if !p.sent.contains(&w) {
                    p.sent.push(w);
                }
            }
            s.save();
            true
        })
    }

    /// `upload`, and the phone's file brought up to it before the change
    /// leaves the queue: the old text would bring the old event back
    fn put_or_delete(&self, url: &str, item: &Pending) -> Upload {
        let mut up = upload(self.http, url, item);
        // Nextcloud says "not found" too when the user may not delete it
        if up == Upload::Gone && is_delete(item) {
            match caldav::read(self.http, url, &item.href) {
                Ok(Some(_)) => up = Upload::Refused(404),
                Ok(None) | Err(DavError::NotFound) => {}
                Err(e) => up = Upload::Retry(e),
            }
        }
        let Upload::Done { etag } = &up else {
            if up == Upload::Gone && is_delete(item) {
                self.keep_copy(item, None);
            }
            return up;
        };
        if is_delete(item) {
            self.keep_copy(item, None);
            return up;
        }
        self.keep_copy(item, Some(&(etag.clone(), item.body.clone())));
        if !etag.is_empty() {
            return up;
        }
        // no etag: often the server changed the text. The file gets what is
        // there now; a newer change looks for itself (`Why::Check`)
        if let Ok(Some(copy)) = caldav::read(self.http, url, &item.href) {
            self.keep_copy(item, Some(&copy));
        }
        up
    }

    /// The server's copy of one resource into the calendar's file. A file
    /// that is not there stays so: with one resource in it, it would look
    /// complete
    fn keep_copy(&self, item: &Pending, copy: Option<&(String, String)>) {
        let Some(mut items) = self.desk.load(&item.cal) else { return };
        match copy {
            Some((etag, raw)) => put_item(&mut items, Item { href: item.href.clone(), etag: etag.clone(), raw: Some(raw.clone()) }),
            None => items.retain(|i| i.href != item.href),
        }
        // not written: the sync that follows gets it again, it is newer
        // than the stored token
        let _ = self.desk.save(&item.cal, &items);
        self.drop_leftover(&item.cal);
    }

    /// A file written after its calendar was removed or erased
    fn drop_leftover(&self, cal: &str) {
        let id = cal.to_string();
        if self.desk.with(move |s| s.data.account_cals.iter().any(|c| c.id == id)) == Some(false) {
            self.desk.forget(&[cal.to_string()]);
        }
    }

    // -- down --

    /// The account's calendars as the server has them now. False when it
    /// does not say: the known ones will do to read, but not to send
    fn list_calendars(&mut self) -> Result<bool, End> {
        let id = self.account.to_string();
        let found = self.with(move |s| {
            let a: Account = s.data.accounts.iter().find(|a| a.id == id)?.clone();
            Some((a, s.data.account_cals.iter().any(|c| c.account == id)))
        })?;
        let Some((a, any)) = found else { return Err(End::Quiet) };
        let list = if a.home.is_empty() {
            caldav::discover(self.http, &server_url(&a.server)).map(|f| (f.calendars, Some((f.principal, f.home))))
        } else {
            caldav::list(self.http, &a.home).map(|l| (l, None))
        };
        let (list, places) = match list {
            Ok(x) => x,
            // without any calendar this is what the user has to know
            Err(e) if !any => {
                self.refused |= e == DavError::Auth;
                self.first.get_or_insert(error_text(&e));
                return Ok(false);
            }
            Err(e) => return self.trouble(e).map(|_| false),
        };
        // a bad answer, or the last calendar was deleted: no telling which
        if list.is_empty() && any {
            self.first.get_or_insert(tr("The server lists no calendars for this account"));
            return Ok(false);
        }
        let (id, at) = (self.account.to_string(), self.at);
        let (stale, told, held, new) = self.with(move |s| {
            let was = (s.data.accounts.clone(), s.data.account_cals.clone(), s.data.pending.len());
            if let (Some((principal, home)), Some(a)) = (places, s.data.accounts.iter_mut().find(|a| a.id == id)) {
                (a.principal, a.home) = (principal, home);
            }
            let told = keep_waiting(s, &id, &list, at);
            let stale = s.set_account_cals(&id, &list);
            let new = (&was.0, &was.1, was.2) != (&s.data.accounts, &s.data.account_cals, s.data.pending.len());
            if new {
                s.save();
            }
            let held = s.data.account_cals.iter().any(|c| c.account == id && c.missing_since != 0);
            (stale, told, held, new)
        })?;
        // not a good sync: something still waits
        self.partial |= held;
        self.news |= new;
        self.tell(told);
        if !stale.is_empty() {
            self.desk.forget(&stale);
        }
        Ok(true)
    }

    fn window(&self) -> (NaiveDate, NaiveDate) {
        crate::ctl_cal::window(self.today)
    }

    fn sync_calendar(&mut self, id: &str) -> Result<Result<(), Fail>, End> {
        let cal = id.to_string();
        let found = self.with(move |s| {
            let c = s.data.account_cals.iter().find(|c| c.id == cal)?.clone();
            let waiting: Vec<String> = s.data.pending.iter().filter(|p| p.cal == cal).map(|p| p.href.clone()).collect();
            Some((c, waiting))
        })?;
        let Some((mut cal, waiting)) = found else { return Ok(Ok(())) };
        let mut items = match self.desk.load(id) {
            Some(v) => v,
            None => {
                // with the old token the events of before would never come
                let i = id.to_string();
                self.with(move |s| {
                    if let Some(c) = s.data.account_cals.iter_mut().find(|c| c.id == i) {
                        c.forget_sync();
                        s.save();
                    }
                })?;
                cal.forget_sync();
                Vec::new()
            }
        };
        let mut known: Vec<Known> = items.iter().map(|i| Known { href: i.href.clone(), etag: i.etag.clone(), has_raw: i.raw.is_some() }).collect();
        // a new event whose answer was lost comes back under our own href
        let have: HashSet<&str> = items.iter().map(|i| i.href.as_str()).collect();
        known.extend(waiting.into_iter().filter(|h| !have.contains(h.as_str())).map(|href| Known { href, ..Default::default() }));

        let (from, to) = self.window();
        let today = self.today.to_string();
        let mut ask = SyncIn { cal: &cal.href, ctag: &cal.ctag, sync_token: &cal.sync_token, known: &known, from, to, daily: cal.last_daily != today };
        let http = Allowed(self.http, self.desk);
        let mut out = caldav::sync(&http, &ask);
        if out.as_ref().is_err_and(|e| *e == DavError::TooBig) && !ask.daily {
            // too many changes for one answer: the window instead, once
            ask.daily = true;
            out = caldav::sync(&http, &ask);
        }
        let daily = ask.daily;
        let out = match out {
            Ok(o) => o,
            // nothing was kept of it: it comes with the next one
            Err(_) if !self.desk.allowed() => return Err(End::Quiet),
            Err(e) => return Ok(Err(Fail::Server(e))),
        };
        // nothing new, for the same day and zone: what the phone shows is
        // right, and only the token may be another
        if out.unchanged && !daily && cal.zone == self.zone && !self.touched.contains(id) {
            if (&out.ctag, &out.sync_token) != (&cal.ctag, &cal.sync_token) {
                self.with(move |s| {
                    if !same_state(s, &cal) {
                        return;
                    }
                    if let Some(c) = s.data.account_cals.iter_mut().find(|c| c.id == cal.id) {
                        (c.ctag, c.sync_token) = (out.ctag, out.sync_token);
                        s.save();
                    }
                })?;
            }
            return Ok(Ok(()));
        }
        calcache::apply(&mut items, &out);
        // erased or removed in the meantime: its data must not come back
        let start = cal.clone();
        if !self.with(move |s| same_state(s, &start))? {
            self.partial = true;
            return Ok(Ok(()));
        }
        // the file first: a new token with old texts would lose events
        if !self.desk.save(id, &items) {
            self.drop_leftover(id);
            return Ok(Err(Fail::Disk));
        }
        let events = expand(&items, (from, to), self.today);
        drop(items);
        let zone = self.zone.to_string();
        let kept = self.with(move |s| {
            if !same_state(s, &cal) {
                return false;
            }
            s.set_account_events(&cal.id, &events);
            if let Some(c) = s.data.account_cals.iter_mut().find(|c| c.id == cal.id) {
                c.ctag = out.ctag;
                c.sync_token = out.sync_token;
                c.zone = zone;
                if daily && out.complete {
                    c.last_daily = today;
                }
            }
            s.save();
            true
        })?;
        if kept {
            self.desk.show();
        } else {
            self.partial = true;
            self.desk.forget(&[id.to_string()]);
        }
        Ok(Ok(()))
    }

    /// A calendar's events from its file, without the network
    fn redraw(&self, id: &str) {
        let Some(items) = self.desk.load(id) else { return };
        let events = expand(&items, self.window(), self.today);
        let id = id.to_string();
        self.desk.with(move |s| {
            s.set_account_events(&id, &events);
            s.save();
        });
        self.desk.show();
    }
}

/// Is the calendar still there, and where this sync found it? An erase
/// starts it again from nothing
fn same_state(s: &Store, was: &AccountCal) -> bool {
    s.data.account_cals.iter().any(|c| c.id == was.id && c.sync_token == was.sync_token && c.ctag == was.ctag && c.last_daily == was.last_daily)
}

/// A held delete whose copy waits nowhere (it should not happen): the
/// event comes back, rather than be lost or wait for good
fn undo_lost_moves(s: &mut Store) -> Vec<Next> {
    let copies: Vec<(String, String)> = s.data.pending.iter().filter_map(|p| p.moved.as_ref()).map(|m| (m.cal.clone(), m.href.clone())).collect();
    let mut back = Vec::new();
    for (cal, href) in copies {
        if s.data.pending.iter().any(|p| p.cal == cal && p.href == href && !is_delete(p)) {
            continue;
        }
        back.extend(move_back(s, &cal, &href));
    }
    back
}

/// A second list without a calendar says it is gone only this many seconds
/// after the first: a fault of the server can last a while
const MISSING: i64 = 300;

/// What waits for calendars the server no longer lists. At first it is held
/// (`AccountCal::missing_since`): one list can be wrong. When a later one
/// says the same, the events stay, as the phone's own, or go back to where
/// they were moved from. `at`: now
fn keep_waiting(s: &mut Store, account: &str, list: &[RemoteCal], at: i64) -> Vec<Next> {
    if list.is_empty() {
        return Vec::new();
    }
    let mut gone: Vec<String> = Vec::new();
    for c in s.data.account_cals.iter_mut().filter(|c| c.account == account && !list.iter().any(|r| r.href == c.href)) {
        if !s.data.pending.iter().any(|p| p.cal == c.id) || (c.missing_since != 0 && at - c.missing_since >= MISSING) {
            c.missing_since = 0;
            gone.push(c.id.clone());
        } else if c.missing_since == 0 || at < c.missing_since {
            // never 0: that is "there"
            c.missing_since = at.max(1);
        }
    }
    let left = |s: &Store, p: &Pending| say(trf("“%1” could not be removed from %2: that calendar is no longer on the server.", &[&p.title, &cal_name(s, &p.cal)]));
    let mut out = Vec::new();
    // moved out of one: the copy is all there is now
    let (olds, rest): (Vec<Pending>, _) = std::mem::take(&mut s.data.pending).into_iter().partition(|p| p.moved.is_some() && gone.contains(&p.cal));
    s.data.pending = rest;
    // a copy that is given up as well has words of its own
    out.extend(olds.iter().filter(|p| p.moved.as_ref().is_some_and(|m| !gone.contains(&m.cal))).map(|p| left(s, p)));
    let items: Vec<Pending> = s.data.pending.iter().filter(|p| gone.contains(&p.cal)).cloned().collect();
    for p in &items {
        if p.is_new {
            out.push(refused(s, p));
        } else if s.pending_done(p.seq) {
            out.push(if is_delete(p) {
                left(s, p)
            } else {
                to_phone(s, p);
                say(trf("The calendar of “%1” is no longer on the server. The event is kept on this phone.", &[&p.title]))
            });
        }
    }
    out
}

/// The server as typed, as a full address: https:// when none is given, no
/// name or password in it
pub fn server_url(typed: &str) -> String {
    let t = typed.trim();
    let full = if t.contains("://") { t.to_string() } else { format!("https://{t}") };
    match url::Url::parse(&full) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => full,
    }
}

// ---- changes made on the phone ----

/// What the user did in the event sheet
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// Only what was touched. `remind`: minutes. `cal`: the calendar
    /// chosen, empty for the phone's own
    Save { time: Option<String>, title: Option<String>, remind: Option<i32>, cal: Option<String> },
    Delete,
}

impl Change {
    /// What the sheet says now against the event as it was opened. None:
    /// nothing was touched
    pub fn touched(was: &Event, time: &str, title: &str, remind: Option<i32>, cal: &str) -> Option<Change> {
        let differs = |now: &str, before: &str| (now != before).then(|| now.to_string());
        let ch = Change::Save {
            // an all-day event has no time: the sheet shows 00:00
            time: if was.all_day { None } else { differs(time, &was.time) },
            title: differs(title.trim(), was.title.trim()),
            remind: remind.filter(|r| *r != was.remind),
            cal: differs(cal, &was.cal),
        };
        (ch != Change::Save { time: None, title: None, remind: None, cal: None }).then_some(ch)
    }
}

/// The event the sheet was opened on, as it is now
#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Event(Box<Event>),
    /// The server changed the same thing: it wins
    Conflict,
    Gone,
}

/// Finds it by what the server knows it by, or by its id when the phone
/// gave it another place since. Both have to agree with what the user saw
/// as far as `ch` goes: a field the server changed as well is the server's,
/// and only the event that was seen is deleted
pub fn find(s: &Store, was: &Event, ch: &Change) -> Found {
    let same = |e: &&Event| !was.cal.is_empty() && e.cal == was.cal && e.href == was.href && e.uid == was.uid;
    let events = &s.data.events;
    let now = events.iter().find(|e| same(e) && e.id == was.id).or_else(|| events.iter().find(same)).or_else(|| events.iter().find(|e| e.id == was.id));
    let Some(now) = now else { return Found::Gone };
    let both = |mine: &Option<String>, before: &str, now: &str| mine.as_ref().is_some_and(|m| now != before && now != m);
    let conflict = match ch {
        Change::Save { time, title, remind, .. } => both(time, &was.time, &now.time) || both(title, &was.title, &now.title) || remind.is_some_and(|r| now.remind != was.remind && now.remind != r),
        Change::Delete => (&was.date, &was.time, &was.end, was.all_day, &was.title, &was.place) != (&now.date, &now.time, &now.end, now.all_day, &now.title, &now.place),
    };
    if conflict { Found::Conflict } else { Found::Event(Box::new(now.clone())) }
}

/// `prepare`'s answer
#[derive(Debug, Clone, PartialEq)]
pub enum Prepared {
    Ready(Box<Ready>),
    /// The phone's file is ahead of the list: again in a moment
    Stale,
    Refused,
}

/// A change worked out in the background, for `commit`
#[derive(Debug, Clone, PartialEq)]
pub struct Ready {
    /// The event as it becomes. None: deleted
    event: Option<Event>,
    /// The text to send to `event.cal`
    body: String,
    /// The version of the old resource it was made on
    etag: String,
    base: String,
}

/// The change waiting for an event: which one, its text and etag
pub type Waiting = Option<(i64, String, String)>;

pub fn waiting(s: &Store, e: &Event) -> Waiting {
    s.data.pending.iter().find(|p| !e.cal.is_empty() && p.cal == e.cal && p.href == e.href).map(|p| (p.seq, p.body.clone(), p.etag_seen.clone()))
}

fn hm(t: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(t, "%H:%M").ok()
}

/// `minutes` after `t`, on the same day: an event into the next one could
/// no longer be changed on the phone
fn later(t: NaiveTime, minutes: i64) -> String {
    match t.overflowing_add_signed(Duration::minutes(minutes)) {
        (e, 0) => e.format("%H:%M").to_string(),
        _ => "23:59".into(),
    }
}

/// The end moves with the start: the event stays as long as it was
fn moved_end(start: &str, end: &str, new_start: &str) -> String {
    match (hm(start), hm(end), hm(new_start)) {
        (Some(a), Some(b), Some(n)) if b > a => later(n, (b - a).num_minutes()),
        _ => end.to_string(),
    }
}

fn to_ics(e: &Event, alarm: i32) -> IcsEvent {
    IcsEvent { uid: e.uid.clone(), date: e.date.clone(), time: e.time.clone(), end: e.end.clone(), all_day: e.all_day, title: e.title.clone(), place: e.place.clone(), alarm: Some(alarm), ..Default::default() }
}

fn new_href(cal: &AccountCal, uid: &str) -> String {
    format!("{}/{uid}.ics", cal.href.trim_end_matches('/'))
}

/// Works out a change to `e`. `base`: the text the phone has for it (etag,
/// raw), from the queue or the calendar's file; not needed for the phone's
/// own events. `to`: the calendar chosen, when it is an account's. Refused:
/// it cannot be done, change nothing. `queued`: `base` is a waiting change
pub fn prepare(e: &Event, base: Option<&(String, String)>, ch: &Change, to: Option<&AccountCal>, zone: &str, stamp: &str, queued: bool) -> Prepared {
    // the file is written before the list: what the user sees is not yet
    // what the file says
    if let Some((_, raw)) = base.filter(|_| !queued && !e.cal.is_empty()) {
        let shown = single(raw, &e.uid).is_some_and(|i| {
            let remind = if i.all_day { 0 } else { i.alarm.unwrap_or(0) };
            (&i.date, &i.time, &i.end, i.all_day, &i.title, &i.place, remind) == (&e.date, &e.time, &e.end, e.all_day, &e.title, &e.place, e.remind)
        });
        if !shown {
            return Prepared::Stale;
        }
    }
    match work_out(e, base, ch, to, zone, stamp) {
        Some(r) => Prepared::Ready(Box::new(r)),
        None => Prepared::Refused,
    }
}

fn work_out(e: &Event, base: Option<&(String, String)>, ch: &Change, to: Option<&AccountCal>, zone: &str, stamp: &str) -> Option<Ready> {
    let ours = e.cal.is_empty();
    let etag = base.map(|b| b.0.clone()).unwrap_or_default();
    let version = base.map(|b| ident(&b.1, &e.uid)).unwrap_or_default();
    if !ours && base.is_none() {
        return None;
    }
    let Change::Save { time, title, remind, cal } = ch else {
        return Some(Ready { event: None, body: String::new(), etag, base: version });
    };
    let time = time.as_ref().unwrap_or(&e.time);
    let title = title.as_ref().unwrap_or(&e.title);
    let cal = cal.as_ref().unwrap_or(&e.cal);
    let mut n = Event { title: title.clone(), remind: remind.unwrap_or(e.remind), reminded: false, ..e.clone() };
    // an all-day event stays one: the sheet has no switch for it
    if !e.all_day {
        n.time = time.clone();
        n.end = moved_end(&e.time, &e.end, time);
    }
    let mut body = String::new();
    if !ours {
        body = ics::patch_event(&base?.1, &to_ics(&n, remind.unwrap_or(ics::KEEP_ALARM)), zone)?;
    }
    if *cal != e.cal {
        n.href.clear();
        n.cal = cal.clone();
        if !cal.is_empty() {
            let to = to.filter(|c| c.id == *cal)?;
            n.uid = ics::new_uid();
            if ours && n.end.is_empty() {
                n.end = hm(&n.time).map(|t| later(t, 60)).unwrap_or_default();
            }
            n.href = new_href(to, &n.uid);
            body = if ours { ics::write_event(&to_ics(&n, n.remind), zone, stamp) } else { ics::set_uid(&body, &e.uid, &n.uid) };
        }
    }
    Some(Ready { event: Some(n), body, etag, base: version })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Applied {
    Done,
    /// The event or its waiting change is not what `prepare` saw: again
    Stale,
    /// Not possible (any more). Nothing changed
    Refused,
}

/// Puts a prepared change into the list and the queue. `was` and `wait`:
/// the event and its waiting change as `prepare` saw them
pub fn commit(s: &mut Store, was: &Event, wait: &Waiting, r: Ready) -> Applied {
    let Some(at) = s.data.events.iter().position(|e| e.id == was.id) else { return Applied::Stale };
    let now = &s.data.events[at];
    if s.event_readonly(now) {
        return Applied::Refused;
    }
    if (Event { reminded: was.reminded, ..now.clone() }) != *was || waiting(s, was) != *wait {
        return Applied::Stale;
    }
    let to = r.event.as_ref().map(|e| e.cal.clone()).unwrap_or_default();
    let stays = r.event.is_some() && to == was.cal;
    if !to.is_empty() && !s.data.account_cals.iter().any(|c| c.id == to && c.writable) {
        return Applied::Refused;
    }
    let before = s.data.events[at].clone();
    // what waited for the old one, if the move has to be undone
    let change = s.data.pending.iter().find(|p| !was.cal.is_empty() && p.cal == was.cal && p.href == was.href && !is_delete(p)).cloned();
    let copy = r.event.as_ref().filter(|e| !e.cal.is_empty()).map(|e| (e.cal.clone(), e.href.clone()));
    if let Some(e) = r.event.as_ref().filter(|e| !e.cal.is_empty()) {
        // the new one before the old one goes
        let own = was.cal.is_empty() || change.as_ref().is_some_and(|c| c.own && c.is_new);
        let p = Pending { own, cal: to, href: e.href.clone(), op: "put".into(), uid: e.uid.clone(), etag_seen: if stays { r.etag.clone() } else { String::new() }, body: r.body, title: e.title.clone(), is_new: !stays, base: if stays { r.base.clone() } else { String::new() }, ..Default::default() };
        if !s.queue(p) {
            return Applied::Refused;
        }
    }
    if !stays && !was.cal.is_empty() {
        // what was held back for this one: for the next copy then, or for
        // none when it is deleted or the phone's own now
        match &copy {
            Some((cal, href)) => s.follow_move(&was.cal, &was.href, cal, href),
            None => {
                s.release_move(&was.cal, &was.href);
            }
        }
        let moved = copy.map(|(cal, href)| Box::new(Move { cal, href, event: before, change }));
        let p = Pending { cal: was.cal.clone(), href: was.href.clone(), op: DELETE.into(), uid: was.uid.clone(), etag_seen: r.etag, title: was.title.clone(), base: r.base, moved, ..Default::default() };
        // cannot fail: the event is not read only, so its calendar is there
        if !s.queue(p) {
            return Applied::Refused;
        }
    }
    match r.event {
        Some(e) => s.data.events[at] = e,
        None => {
            s.data.events.remove(at);
        }
    }
    Applied::Done
}

/// A new event in an account's calendar. False, and nothing added, when
/// the calendar is not there or cannot be written
pub fn add_event(s: &mut Store, cal: &str, date: &str, time: &str, title: &str, remind: i32, zone: &str, stamp: &str) -> bool {
    let Some(c) = s.data.account_cals.iter().find(|c| c.id == cal && c.writable).cloned() else { return false };
    let uid = ics::new_uid();
    let e = Event { cal: c.id.clone(), href: new_href(&c, &uid), uid, remind, end: hm(time).map(|t| later(t, 60)).unwrap_or_default(), ..Event::new(date, time, title) };
    let body = ics::write_event(&to_ics(&e, remind), zone, stamp);
    if !s.queue(Pending { cal: c.id, href: e.href.clone(), op: "put".into(), uid: e.uid.clone(), body, title: title.into(), is_new: true, ..Default::default() }) {
        return false;
    }
    let id = s.add_event_full(date, time, title, remind);
    if let Some(x) = s.data.events.iter_mut().find(|x| x.id == id) {
        *x = Event { id, ..e };
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dav::Resp;
    use crate::store::Data;
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, HashMap, VecDeque};

    const HOME: &str = "https://dav.example.test/cal/";
    const URL: &str = "https://dav.example.test/cal/work/";
    const CAL: &str = "a1/c1";
    /// No zone: times are written as they are, wherever the tests run
    const ZONE: &str = "";

    fn today() -> NaiveDate {
        "2026-12-26".parse().unwrap()
    }
    fn href(n: &str) -> String {
        format!("{URL}{n}.ics")
    }
    /// An event as another app writes it, with a line the phone does not know
    fn text(uid: &str, title: &str, stamp: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:{stamp}\r\nDTSTART:20261228T090000\r\nDTEND:20261228T100000\r\nSUMMARY:{title}\r\nX-NOTE:keep me\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
    }
    const OLD: &str = "20261201T080000Z";
    const LATER: &str = "20261226T110000Z";

    // ---- a small CalDAV server ----

    #[derive(Clone, Debug)]
    struct Call {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }
    impl Call {
        fn header(&self, k: &str) -> &str {
            self.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or("")
        }
        fn kind(&self) -> &'static str {
            match self.method.as_str() {
                "PUT" => "put",
                "DELETE" => "delete",
                "GET" => "file",
                "PROPFIND" if self.header("Depth") == "1" => "list",
                "PROPFIND" => "state",
                _ if self.body.contains("sync-collection") => "delta",
                _ if self.body.contains("calendar-query") => "query",
                _ => "get",
            }
        }
    }

    /// What happens to one request instead of the server's own answer
    enum Fault {
        Status(u16),
        /// done on the server, but the answer never comes
        Lost,
        /// never got there
        Down,
        TooBig,
        /// all well: for the ones after it
        None,
    }

    const HOME_PATH: &str = "/cal/";

    #[derive(Default)]
    struct Server<'a> {
        items: RefCell<BTreeMap<String, (String, String)>>,
        /// (version, path): what changed when
        log: RefCell<Vec<String>>,
        faults: RefCell<VecDeque<(&'static str, Fault)>>,
        calls: RefCell<Vec<Call>>,
        /// PUT answers carry no etag
        shy: Cell<bool>,
        /// as Nextcloud: nothing is said of a missing resource in a
        /// multiget, and "if it is this version" is a 412 on it, not a 404
        mute: Cell<bool>,
        /// the calendars listed; empty: just "work"
        cals: RefCell<Vec<&'static str>>,
        /// what the next lists have, before `cals` again; empty: nothing
        lists: RefCell<VecDeque<Vec<&'static str>>>,
        /// runs while a request is on its way
        during: RefCell<Option<(&'static str, Box<dyn Fn() + 'a>)>>,
        look: RefCell<Option<Box<dyn Fn(&Call) + 'a>>>,
        /// outside the window: not in the answer to a query
        hidden: RefCell<BTreeSet<String>>,
    }

    impl Server<'_> {
        fn set(&self, n: &str, raw: &str) -> String {
            let path = format!("/cal/work/{n}.ics");
            self.set_path(&path, raw)
        }
        fn set_path(&self, path: &str, raw: &str) -> String {
            self.log.borrow_mut().push(path.into());
            let etag = format!("\"v{}\"", self.log.borrow().len());
            self.items.borrow_mut().insert(path.into(), (etag.clone(), raw.into()));
            etag
        }
        fn drop_item(&self, n: &str) {
            let path = format!("/cal/work/{n}.ics");
            self.items.borrow_mut().remove(&path);
            self.log.borrow_mut().push(path);
        }
        fn raw(&self, n: &str) -> Option<String> {
            self.items.borrow().get(&format!("/cal/work/{n}.ics")).map(|x| x.1.clone())
        }
        fn fail(&self, kind: &'static str, f: Fault) {
            self.faults.borrow_mut().push_back((kind, f));
        }
        fn kinds(&self) -> Vec<&'static str> {
            self.calls.borrow().iter().map(Call::kind).collect()
        }
        fn count(&self, kind: &str) -> usize {
            self.kinds().iter().filter(|k| **k == kind).count()
        }
        fn puts(&self) -> Vec<(String, String)> {
            self.calls.borrow().iter().filter(|c| c.kind() == "put").map(|c| (c.header("If-Match").into(), c.header("If-None-Match").into())).collect()
        }
        fn answer(&self, c: &Call) -> (u16, String, String) {
            let ok = |inner: String| (207, String::new(), format!(r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:cs="http://calendarserver.org/ns/">{inner}</d:multistatus>"#));
            let prop = |path: &str, p: String| format!("<d:response><d:href>{path}</d:href><d:propstat><d:prop>{p}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>");
            let gone = |path: &str| format!("<d:response><d:href>{path}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>");
            let n = self.log.borrow().len();
            let now = self.items.borrow().get(&c.path).map(|x| x.0.clone());
            let blocked = (c.header("If-None-Match") == "*" && now.is_some())
                || match c.header("If-Match") {
                    "" => false,
                    "*" => now.is_none(),
                    m => now.as_deref() != Some(m) && (now.is_some() || c.kind() == "put" || self.mute.get()),
                };
            match c.kind() {
                "put" | "delete" if blocked => (412, String::new(), String::new()),
                "put" => {
                    let etag = self.set_path(&c.path, &c.body);
                    (if now.is_some() { 204 } else { 201 }, if self.shy.get() { String::new() } else { etag }, String::new())
                }
                "file" => (if now.is_some() { 200 } else { 404 }, String::new(), String::new()),
                "delete" if now.is_none() => (404, String::new(), String::new()),
                "delete" => {
                    self.items.borrow_mut().remove(&c.path);
                    self.log.borrow_mut().push(c.path.clone());
                    (204, String::new(), String::new())
                }
                "list" => {
                    let names = self.cals.borrow().clone();
                    let once = if c.path == HOME_PATH { self.lists.borrow_mut().pop_front() } else { None };
                    let names = if let Some(once) = once { once } else if c.path == "/cal2/" { vec!["shared"] } else if names.is_empty() { vec!["work"] } else { names };
                    ok(names.iter().map(|n| prop(&format!("{}{n}/", c.path), format!("<d:resourcetype><d:collection/><c:calendar/></d:resourcetype><d:displayname>{n}</d:displayname>"))).collect())
                }
                "state" => ok(prop(&c.path, format!("<d:sync-token>{n}</d:sync-token>"))),
                "query" => ok(self.items.borrow().iter().filter(|(p, _)| p.starts_with(&c.path) && !self.hidden.borrow().contains(*p)).map(|(p, (e, _))| prop(p, format!("<d:getetag>{e}</d:getetag>"))).collect()),
                "delta" => {
                    let from: usize = c.body.split("<d:sync-token>").nth(1).unwrap().split('<').next().unwrap().parse().unwrap();
                    let changed: BTreeSet<String> = self.log.borrow()[from..].iter().filter(|p| p.starts_with(&c.path)).cloned().collect();
                    let each = changed.iter().map(|p| match self.items.borrow().get(p) {
                        Some((e, _)) => prop(p, format!("<d:getetag>{e}</d:getetag>")),
                        None => gone(p),
                    });
                    ok(each.collect::<String>() + &format!("<d:sync-token>{n}</d:sync-token>"))
                }
                _ => {
                    let asked = c.body.split("<d:href>").skip(1).map(|p| p.split("</d:href>").next().unwrap());
                    ok(asked
                        .filter(|p| !self.mute.get() || self.items.borrow().contains_key(*p))
                        .map(|p| match self.items.borrow().get(p) {
                            Some((e, raw)) => prop(p, format!("<d:getetag>{e}</d:getetag><c:calendar-data>{raw}</c:calendar-data>")),
                            None => gone(p),
                        })
                        .collect())
                }
            }
        }
    }

    impl Http for Server<'_> {
        fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> Result<Resp, String> {
            let path = url::Url::parse(url).unwrap().path().to_string();
            let c = Call { method: method.into(), path, headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), body: body.into() };
            self.calls.borrow_mut().push(c.clone());
            if let Some(f) = self.look.borrow().as_ref() {
                f(&c);
            }
            let first = self.faults.borrow().front().is_some_and(|f| f.0 == c.kind());
            let fault = if first { self.faults.borrow_mut().pop_front().map(|f| f.1) } else { None };
            let (status, etag, body) = match fault {
                Some(Fault::Status(s)) => (s, String::new(), String::new()),
                Some(Fault::Down) => return Err("Connection Failed".into()),
                Some(Fault::TooBig) => return Ok(Resp { status: 207, too_big: true, ..Default::default() }),
                Some(Fault::Lost) => {
                    self.answer(&c);
                    return Err("Network Error".into());
                }
                Some(Fault::None) | None => self.answer(&c),
            };
            let act = if self.during.borrow().as_ref().is_some_and(|d| d.0 == c.kind()) { self.during.borrow_mut().take() } else { None };
            if let Some((_, f)) = act {
                f();
            }
            Ok(Resp { status, etag, body, ..Default::default() })
        }
    }

    // ---- a phone ----

    struct Phone {
        store: RefCell<Store>,
        files: RefCell<HashMap<String, Vec<Item>>>,
        full: Cell<bool>,
        /// requests looked at before the screen goes off
        left: Cell<i32>,
        /// runs when a calendar's file is written
        saving: RefCell<Option<Box<dyn Fn(&Phone)>>>,
        zone: RefCell<String>,
        /// the clock; a sync comes some minutes after the last
        now: Cell<i64>,
        /// the Calendar was removed
        gone: Cell<bool>,
        /// files written, lists drawn
        writes: Cell<usize>,
        shows: Cell<usize>,
    }

    impl Desk for Phone {
        fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut Store) -> R + Send + 'static) -> Option<R> {
            Some(f(&mut self.store.borrow_mut()))
        }
        fn go_on(&self) -> bool {
            self.left.set(self.left.get() - 1);
            self.left.get() >= 0 && !self.gone.get()
        }
        fn allowed(&self) -> bool {
            !self.gone.get()
        }
        fn load(&self, cal: &str) -> Option<Vec<Item>> {
            self.files.borrow().get(cal).cloned()
        }
        fn save(&self, cal: &str, items: &[Item]) -> bool {
            if self.full.get() {
                return false;
            }
            self.files.borrow_mut().insert(cal.into(), items.to_vec());
            self.writes.set(self.writes.get() + 1);
            let f = self.saving.borrow_mut().take();
            if let Some(f) = f {
                f(self);
            }
            true
        }
        fn forget(&self, cals: &[String]) {
            self.files.borrow_mut().retain(|k, _| !cals.contains(k));
        }
        fn show(&self) {
            self.shows.set(self.shows.get() + 1);
        }
    }

    impl Phone {
        fn with_store(mut s: Store) -> Phone {
            s.add_account(Account { kind: "caldav".into(), user: "ada".into(), server: "https://dav.example.test/".into(), home: HOME.into(), cal: true, ..Default::default() });
            let _ = s.set_account_cals("a1", &[RemoteCal { href: URL.into(), name: "Work".into(), writable: true, ..Default::default() }]);
            Phone { store: RefCell::new(s), files: Default::default(), full: Cell::new(false), left: Cell::new(1000), saving: RefCell::new(None), zone: RefCell::new(ZONE.into()), now: Cell::new(0), gone: Cell::new(false), writes: Cell::new(0), shows: Cell::new(0) }
        }
        fn new() -> Phone {
            Self::with_store(Store::memory(Data::default()))
        }
        fn sync(&self, http: &Server) -> Outcome {
            self.sync_as(http, "a1")
        }
        fn sync_as(&self, http: &Server, account: &str) -> Outcome {
            http.calls.borrow_mut().clear();
            self.now.set(self.now.get() + 1000);
            run_account(http, self, account, ZONE, today(), self.now.get())
        }
        fn event(&self, title: &str) -> Event {
            self.store.borrow().data.events.iter().find(|e| e.title == title).unwrap_or_else(|| panic!("no {title}: {:?}", self.titles())).clone()
        }
        fn titles(&self) -> Vec<String> {
            let mut v: Vec<String> = self.store.borrow().data.events.iter().map(|e| e.title.clone()).collect();
            v.sort();
            v
        }
        fn queue(&self) -> Vec<Pending> {
            self.store.borrow().data.pending.clone()
        }
        fn cal(&self) -> AccountCal {
            self.store.borrow().data.account_cals[0].clone()
        }
        fn account(&self) -> Account {
            self.store.borrow().data.accounts[0].clone()
        }
        /// As `ctl_caldav::change`
        fn change(&self, title: &str, ch: Change) -> Applied {
            let was = self.event(title);
            self.change_opened(&was, ch).unwrap()
        }
        /// The sheet's Save on an event opened earlier
        fn save_opened(&self, was: &Event, time: &str, title: &str, cal: &str) -> Result<Applied, Found> {
            self.change_opened(was, Change::touched(was, time, title, None, cal).expect("something touched"))
        }
        fn change_opened(&self, was: &Event, ch: Change) -> Result<Applied, Found> {
            let mut s = self.store.borrow_mut();
            let e = match find(&s, was, &ch) {
                Found::Event(e) => *e,
                f => return Err(f),
            };
            let wait = waiting(&s, &e);
            let base = match &wait {
                Some((_, b, t)) => Some((t.clone(), b.clone())),
                None => self.load(&e.cal).and_then(|v| v.into_iter().find(|i| i.href == e.href)).and_then(|i| Some((i.etag, i.raw?))),
            };
            let to = match &ch {
                Change::Save { cal, .. } => s.data.account_cals.iter().find(|c| Some(&c.id) == cal.as_ref()).cloned(),
                _ => None,
            };
            Ok(match prepare(&e, base.as_ref(), &ch, to.as_ref(), &self.zone.borrow(), LATER, wait.is_some()) {
                Prepared::Ready(r) => commit(&mut s, &e, &wait, *r),
                Prepared::Stale => Applied::Stale,
                Prepared::Refused => Applied::Refused,
            })
        }
        fn rename(&self, from: &str, to: &str) {
            let e = self.event(from);
            assert_eq!(self.change(from, save(&e.time, to, None, &e.cal)), Applied::Done);
        }
        fn delete(&self, title: &str) {
            assert_eq!(self.change(title, Change::Delete), Applied::Done);
        }
        fn add(&self, title: &str) {
            assert!(add_event(&mut self.store.borrow_mut(), CAL, "2026-12-29", "09:00", title, 30, ZONE, LATER));
        }
    }

    /// A phone and a server that agree on the event "A" (a.ics)
    fn synced<'a>() -> (Phone, Server<'a>) {
        let (p, h) = (Phone::new(), Server::default());
        h.set("a", &text("a", "A", OLD));
        let o = p.sync(&h);
        assert_eq!((o.toasts.len(), o.error), (0, None));
        assert_eq!(p.titles(), ["A"]);
        (p, h)
    }

    /// Phone and server show the same, and nothing waits
    fn settled(p: &Phone, h: &Server, titles: &[&str]) {
        assert_eq!(p.titles(), titles, "on the phone");
        let mut there: Vec<String> = h.items.borrow().values().map(|(_, raw)| ics::parse(raw, today(), today()).events[0].title.clone()).collect();
        there.sort();
        assert_eq!(there, titles, "on the server");
        assert!(p.queue().is_empty());
    }

    // ---- the brief's tests ----

    struct Script(RefCell<VecDeque<(u16, &'static str)>>, RefCell<Vec<Call>>);
    impl Script {
        fn new(v: &[(u16, &'static str)]) -> Self {
            Script(RefCell::new(v.iter().copied().collect()), Default::default())
        }
    }
    impl Http for Script {
        fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> Result<Resp, String> {
            self.1.borrow_mut().push(Call { method: method.into(), path: url.into(), headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), body: body.into() });
            let (status, etag) = self.0.borrow_mut().pop_front().expect("one request too many");
            Ok(Resp { status, etag: etag.into(), ..Default::default() })
        }
    }

    fn put(n: &str, etag: &str, is_new: bool) -> Pending {
        Pending { cal: CAL.into(), href: href(n), op: "put".into(), uid: n.into(), etag_seen: etag.into(), body: text(n, n, LATER), title: n.into(), is_new, ..Default::default() }
    }

    #[test]
    fn upload_status_mapping() {
        let send = |p: &Pending, status, etag| {
            let h = Script::new(&[(status, etag)]);
            let u = upload(&h, URL, p);
            let c = h.1.borrow()[0].clone();
            (u, c)
        };
        let edit = put("a", "\"1\"", false);
        let (u, c) = send(&edit, 201, "\"2\"");
        assert_eq!(u, Upload::Done { etag: "\"2\"".into() });
        assert_eq!((c.method.as_str(), c.header("If-Match"), c.header("If-None-Match")), ("PUT", "\"1\"", ""));
        assert!(c.header("Content-Type").starts_with("text/calendar"));
        let (_, c) = send(&put("a", "", true), 201, "");
        assert_eq!((c.header("If-Match"), c.header("If-None-Match")), ("", "*"));
        assert_eq!(send(&edit, 204, "W/\"2\"").0, Upload::Done { etag: String::new() }, "a weak etag cannot be used");
        assert_eq!(send(&edit, 412, "").0, Upload::Conflict);
        assert_eq!(send(&edit, 404, "").0, Upload::Gone);
        assert_eq!(send(&edit, 401, "").0, Upload::Auth);
        assert_eq!(send(&edit, 403, "").0, Upload::Refused(403));
        assert_eq!(send(&edit, 507, "").0, Upload::Full);
        for s in [408, 423, 429, 500, 503] {
            assert_eq!(send(&edit, s, "").0, Upload::Retry(DavError::Status(s)));
        }
        let del = Pending { op: DELETE.into(), ..edit.clone() };
        let (_, c) = send(&del, 204, "");
        assert_eq!((c.method.as_str(), c.header("If-Match"), c.body.as_str()), ("DELETE", "\"1\"", ""));
        let (_, c) = send(&Pending { etag_seen: String::new(), ..del }, 204, "");
        assert_eq!(c.header("If-Match"), "");
        // an edit is never sent without a condition
        assert_eq!(send(&put("a", "", false), 204, "").1.header("If-Match"), "*");
    }

    #[test]
    fn a_sign_in_page_is_not_a_saved_event() {
        struct Login;
        impl Http for Login {
            fn send(&self, _: &str, url: &str, _: &[(&str, &str)], _: &str) -> Result<Resp, String> {
                Ok(if url.ends_with("/login") { Resp { status: 200, ..Default::default() } } else { Resp { status: 302, location: "/login".into(), ..Default::default() } })
            }
        }
        assert!(matches!(upload(&Login, URL, &put("a", "", true)), Upload::Retry(_)));
    }

    #[test]
    fn conflict_server_wins_and_queue_continues() {
        let (p, h) = synced();
        p.rename("A", "Mine");
        p.add("New");
        h.set("a", &text("a", "Theirs", LATER));
        let o = p.sync(&h);
        assert_eq!(o.toasts, ["“Mine” was changed on the server. The server copy is kept."]);
        assert_eq!(h.kinds()[..4], ["list", "put", "get", "put"]);
        settled(&p, &h, &["New", "Theirs"]);
    }

    #[test]
    fn refused_new_event_stays_on_phone() {
        let (p, h) = synced();
        p.add("New");
        h.fail("put", Fault::Status(403));
        let o = p.sync(&h);
        assert_eq!(o.toasts, ["“New” could not be saved to work. It is kept on this phone."]);
        let e = p.event("New");
        assert_eq!((e.cal.as_str(), e.href.as_str()), ("", ""));
        assert!(p.queue().is_empty());
        assert_eq!(p.titles(), ["A", "New"]);
        // and stays there
        p.sync(&h);
        assert_eq!(p.titles(), ["A", "New"]);
    }

    #[test]
    fn auth_stops_and_keeps_queue() {
        let (p, h) = synced();
        p.rename("A", "B");
        p.add("New");
        h.fail("put", Fault::Status(401));
        let o = p.sync(&h);
        assert_eq!(h.kinds(), ["list", "put"]);
        assert_eq!(p.queue().len(), 2);
        assert_eq!(o.error.as_deref(), Some("Wrong username or password"));
        assert_eq!(p.account().error, "Wrong username or password");
        // the right password again: all goes up, the error goes
        p.sync(&h);
        settled(&p, &h, &["B", "New"]);
        assert_eq!((p.account().error.as_str(), p.account().last_sync), ("", p.now.get()));
    }

    // ---- the queue ----

    #[test]
    fn changes_go_up_and_keep_the_servers_lines() {
        let (p, h) = synced();
        p.rename("A", "B");
        p.add("New");
        assert_eq!(p.titles(), ["B", "New"], "at once");
        p.sync(&h);
        settled(&p, &h, &["B", "New"]);
        let raw = h.raw("a").unwrap();
        assert!(raw.contains("X-NOTE:keep me"));
        assert_eq!(raw.matches('\n').count(), raw.matches("\r\n").count());
        p.delete("B");
        p.sync(&h);
        settled(&p, &h, &["New"]);
        // nothing left to say
        p.sync(&h);
        assert_eq!(h.kinds(), ["list", "delta"]);
        settled(&p, &h, &["New"]);
    }

    #[test]
    fn full_and_no_answer_stop_and_keep() {
        for (fault, error) in [(Fault::Status(507), "The server is full"), (Fault::Status(503), "The server did not answer"), (Fault::Status(429), "The server did not answer"), (Fault::Down, "No network"), (Fault::Lost, "The server did not answer")] {
            let (p, h) = synced();
            p.rename("A", "B");
            let lost = matches!(fault, Fault::Lost);
            h.fail("put", fault);
            assert_eq!(p.sync(&h).error.as_deref(), Some(error));
            // one lost answer is not yet a lost connection
            assert_eq!(h.kinds().len() == 2, !lost);
            assert_eq!((p.queue().len(), p.titles()), (1, vec!["B".to_string()]));
        }
    }

    #[test]
    fn marked_as_tried_on_disk_before_it_is_sent() {
        let dir = std::env::temp_dir().join(format!("cheip-calsync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Phone::with_store(Store::open(dir.clone()));
        let h = Server::default();
        p.add("New");
        p.store.borrow().save();
        let seen = std::rc::Rc::new(Cell::new(0));
        let (d, n) = (dir.clone(), seen.clone());
        *h.look.borrow_mut() = Some(Box::new(move |c| {
            if c.kind() == "put" {
                let on_disk = Store::open(d.clone());
                assert!(on_disk.data.pending[0].tried && on_disk.data.pending[0].sent.len() == 2);
                n.set(n.get() + 1);
            }
        }));
        p.sync(&h);
        assert_eq!(seen.get(), 1);
        assert!(Store::open(dir.clone()).data.pending.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn edited_during_the_upload() {
        // with an etag in the answer, and without
        for shy in [false, true] {
            let (p, h) = synced();
            let p = std::rc::Rc::new(p);
            h.shy.set(shy);
            p.rename("A", "B");
            let q = p.clone();
            *h.during.borrow_mut() = Some(("put", Box::new(move || q.rename("B", "C"))));
            assert!(p.sync(&h).toasts.is_empty());
            settled(&p, &h, &["C"]);
            assert_eq!(h.puts(), [("\"v1\"".into(), String::new()), ("\"v2\"".into(), String::new())]);
        }
    }

    #[test]
    fn a_new_event_edited_or_deleted_during_the_upload() {
        let p = std::rc::Rc::new(Phone::new());
        let h = Server::default();
        p.add("New");
        let q = p.clone();
        *h.during.borrow_mut() = Some(("put", Box::new(move || q.rename("New", "Newer"))));
        p.sync(&h);
        settled(&p, &h, &["Newer"]);
        p.add("Oops");
        let q = p.clone();
        *h.during.borrow_mut() = Some(("put", Box::new(move || q.delete("Oops"))));
        p.sync(&h);
        settled(&p, &h, &["Newer"]);
    }

    #[test]
    fn put_back_during_the_delete() {
        let (p, h) = synced();
        let p = std::rc::Rc::new(p);
        let e = p.event("A");
        p.delete("A");
        let q = p.clone();
        *h.during.borrow_mut() = Some(("delete", Box::new(move || {
            let mut s = q.store.borrow_mut();
            assert!(s.queue(Pending { body: text("a", "Back", LATER), ..put("a", "\"v1\"", false) }));
            s.data.events.push(Event { title: "Back".into(), ..e.clone() });
        })));
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!(h.puts(), [(String::new(), "*".into())]);
        settled(&p, &h, &["Back"]);
    }

    #[test]
    fn lost_answer_to_a_new_event() {
        let (p, h) = (Phone::new(), Server::default());
        p.add("New");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        // as it is, or edited in between
        for (last, name) in [(false, "New"), (true, "Newer")] {
            if last {
                p.add("New");
                h.fail("put", Fault::Lost);
                p.sync(&h);
                p.rename("New", name);
            }
            assert!(p.sync(&h).toasts.is_empty());
            settled(&p, &h, &[name]);
            p.delete(name);
            p.sync(&h);
            settled(&p, &h, &[]);
        }
    }

    #[test]
    fn a_new_event_the_server_rewrote_is_still_ours() {
        let (p, h) = (Phone::new(), Server::default());
        p.add("New");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        let (path, (_, raw)) = h.items.borrow().iter().next().map(|(k, v)| (k.clone(), v.clone())).unwrap();
        h.set_path(&path, &raw.replace(LATER, "20261226T235959Z"));
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["New"]);
    }

    #[test]
    fn the_address_of_a_new_event_is_taken() {
        let (p, h) = (Phone::new(), Server::default());
        p.add("New");
        let path = url::Url::parse(&p.queue()[0].href).unwrap().path().to_string();
        h.set_path(&path, &text("other", "Other", OLD));
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["New", "Other"]);
        let e = p.event("New");
        assert!(h.items.borrow().values().any(|(_, raw)| raw.contains(&format!("UID:{}", e.uid))) && e.href.contains(&e.uid));
    }

    #[test]
    fn lost_answer_to_an_edit_and_a_second_edit() {
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        p.rename("B", "C");
        // that one does not even get there: the first is still ours
        h.fail("put", Fault::Down);
        p.sync(&h);
        p.rename("C", "D");
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!(h.kinds()[..4], ["list", "put", "get", "put"]);
        settled(&p, &h, &["D"]);
        assert!(h.raw("a").unwrap().contains("X-NOTE:keep me"));
    }

    #[test]
    fn lost_answer_to_an_edit_then_a_delete() {
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        p.delete("B");
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &[]);
    }

    #[test]
    fn lost_answer_to_a_delete_and_put_back() {
        // the server says 412 or 404 to an edit of what is gone
        for fault in [None, Some(Fault::Status(404))] {
            let (p, h) = synced();
            let e = p.event("A");
            p.delete("A");
            h.fail("delete", Fault::Lost);
            p.sync(&h);
            assert!(h.raw("a").is_none());
            {
                let mut s = p.store.borrow_mut();
                assert!(s.queue(Pending { body: text("a", "Back", LATER), title: "Back".into(), ..put("a", "\"v1\"", false) }));
                s.data.events.push(Event { title: "Back".into(), ..e });
            }
            if let Some(f) = fault {
                h.fail("put", f);
            }
            assert!(p.sync(&h).toasts.is_empty());
            assert_eq!(h.puts().last().unwrap(), &(String::new(), "*".to_string()));
            settled(&p, &h, &["Back"]);
        }
    }

    #[test]
    fn a_real_conflict_on_a_tried_change() {
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        // somebody changes it after our own edit got there
        h.set("a", &text("a", "Theirs", "20261226T120000Z"));
        p.rename("B", "C");
        assert_eq!(p.sync(&h).toasts, ["“C” was changed on the server. The server copy is kept."]);
        settled(&p, &h, &["Theirs"]);
        // and a delete of an old version is no delete
        p.delete("Theirs");
        h.set("a", &text("a", "Newest", "20261226T130000Z"));
        assert_eq!(p.sync(&h).toasts.len(), 1);
        settled(&p, &h, &["Newest"]);
    }

    #[test]
    fn one_retry_in_a_sync() {
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        p.rename("B", "C");
        h.fail("put", Fault::Status(412));
        h.fail("put", Fault::Status(412));
        assert_eq!(p.sync(&h).toasts, ["The server does not take “C” yet. It is kept on this phone and tried again."]);
        assert_eq!(h.count("put"), 2);
        assert_eq!((p.queue().len(), p.titles()), (1, vec!["C".to_string()]));
        p.sync(&h);
        settled(&p, &h, &["C"]);
    }

    #[test]
    fn no_etag_never_overwrites_blindly() {
        // the phone's file has no etag for it
        let forget_etag = |p: &Phone| p.files.borrow_mut().get_mut(CAL).unwrap()[0].etag.clear();
        let (p, h) = synced();
        forget_etag(&p);
        p.rename("A", "B");
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!(h.kinds()[..3], ["list", "get", "put"]);
        assert_eq!(h.puts()[0].0, "\"v1\"");
        settled(&p, &h, &["B"]);

        let (p, h) = synced();
        forget_etag(&p);
        p.rename("A", "B");
        h.set("a", &text("a", "Theirs", LATER));
        assert_eq!(p.sync(&h).toasts.len(), 1);
        assert_eq!(h.count("put"), 0);
        settled(&p, &h, &["Theirs"]);
        // a delete goes without a condition, as nothing says which version
        forget_etag(&p);
        p.delete("Theirs");
        p.sync(&h);
        settled(&p, &h, &[]);
    }

    #[test]
    fn the_servers_copy_wins_only_once_it_is_here() {
        for fault in [Fault::Down, Fault::Status(503)] {
            let (p, h) = synced();
            p.rename("A", "Mine");
            h.set("a", &text("a", "Theirs", LATER));
            h.fail("get", fault);
            let o = p.sync(&h);
            assert!(o.toasts.is_empty() && o.error.is_some());
            assert_eq!(h.kinds(), ["list", "put", "get"]);
            assert_eq!((p.queue().len(), p.titles()), (1, vec!["Mine".to_string()]));
            p.sync(&h);
            settled(&p, &h, &["Theirs"]);
        }
    }

    #[test]
    fn edit_of_an_event_deleted_on_the_server() {
        for fault in [None, Some(Fault::Status(404))] {
            let (p, h) = synced();
            p.rename("A", "B");
            h.drop_item("a");
            if let Some(f) = fault {
                h.fail("put", f);
            }
            assert_eq!(p.sync(&h).toasts, ["“B” was deleted on the server."]);
            settled(&p, &h, &[]);
        }
        // a 404 alone is not enough: the server still has it
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Status(404));
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["B"]);
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Status(404));
        h.fail("put", Fault::Status(404));
        assert_eq!(p.sync(&h).toasts, ["“B” could not be changed on the server."]);
        settled(&p, &h, &["A"]);
    }

    #[test]
    fn a_refused_edit_or_delete_shows_the_server_again() {
        for delete in [false, true] {
            let (p, h) = synced();
            if delete {
                p.delete("A");
            } else {
                p.rename("A", "B");
            }
            h.fail(if delete { "delete" } else { "put" }, Fault::Status(403));
            assert_eq!(p.sync(&h).toasts.len(), 1);
            settled(&p, &h, &["A"]);
        }
        // also when the account stops right after it
        let (p, h) = synced();
        p.rename("A", "B");
        p.add("New");
        h.fail("put", Fault::Status(403));
        h.fail("put", Fault::Down);
        p.sync(&h);
        assert_eq!(p.titles(), ["A", "New"]);
    }

    #[test]
    fn what_went_up_stays_on_screen_when_the_account_stops() {
        let (p, h) = synced();
        p.rename("A", "B");
        p.add("New");
        h.fail("put", Fault::None);
        h.fail("put", Fault::Down);
        p.sync(&h);
        assert_eq!((h.kinds(), p.queue().len()), (vec!["list", "put", "put"], 1));
        assert_eq!(p.titles(), ["B", "New"], "not the old text from the file");
        assert_eq!(p.files.borrow()[CAL][0].etag, "\"v2\"");
        p.delete("B");
        h.fail("delete", Fault::Status(500));
        p.sync(&h);
        assert_eq!(p.titles(), ["New"]);
        p.sync(&h);
        settled(&p, &h, &["New"]);
    }

    // ---- coming down ----

    #[test]
    fn out_of_the_window_is_not_deleted() {
        let (p, h) = synced();
        h.set("c", &text("c", "C", OLD));
        p.sync(&h);
        p.rename("A", "B");
        // still on the server, but no longer in its list of the window
        h.hidden.borrow_mut().insert("/cal/work/a.ics".into());
        p.store.borrow_mut().data.account_cals[0].last_daily.clear();
        h.fail("put", Fault::Status(500));
        assert!(p.sync(&h).toasts.is_empty());
        assert!(!p.files.borrow()[CAL].iter().any(|i| i.href == href("a")));
        assert_eq!((p.queue().len(), p.titles()), (1, vec!["B".to_string(), "C".to_string()]));
    }

    #[test]
    fn a_lost_file_means_a_full_sync() {
        let (p, h) = synced();
        p.files.borrow_mut().clear();
        p.sync(&h);
        assert_eq!(h.kinds(), ["list", "state", "query", "get"]);
        settled(&p, &h, &["A"]);
        assert_eq!(p.files.borrow()[CAL].len(), 1);
    }

    #[test]
    fn no_new_token_without_the_file() {
        let (p, h) = synced();
        let before = p.cal();
        h.set("b", &text("b", "B", OLD));
        p.full.set(true);
        assert_eq!(p.sync(&h).error.as_deref(), Some("The calendar could not be saved on the phone"));
        assert_eq!(p.cal(), before);
        p.full.set(false);
        p.sync(&h);
        settled(&p, &h, &["A", "B"]);
        assert_ne!(p.cal().sync_token, before.sync_token);
    }

    #[test]
    fn the_file_is_written_before_the_token() {
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        let before = p.cal().sync_token;
        *p.saving.borrow_mut() = Some(Box::new(move |p| assert_eq!(p.cal().sync_token, before)));
        p.sync(&h);
        assert!(p.saving.borrow().is_none());
    }

    #[test]
    fn the_day_is_done_only_when_complete() {
        let (p, h) = synced();
        assert_eq!(p.cal().last_daily, "2026-12-26");
        p.store.borrow_mut().data.account_cals[0].last_daily = "2026-12-25".into();
        // listed, but gone from the answer: a resource with no text
        h.set("b", "");
        p.sync(&h);
        assert_eq!(p.cal().last_daily, "2026-12-25");
        h.set("b", &text("b", "B", OLD));
        p.sync(&h);
        assert_eq!(p.cal().last_daily, "2026-12-26");
    }

    #[test]
    fn a_report_too_big_becomes_a_window_pass_once() {
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        h.fail("delta", Fault::TooBig);
        assert_eq!(p.sync(&h).error, None);
        assert_eq!(h.kinds()[..4], ["list", "delta", "state", "query"]);
        settled(&p, &h, &["A", "B"]);
        h.fail("delta", Fault::TooBig);
        h.fail("query", Fault::TooBig);
        assert_eq!(p.sync(&h).error.as_deref(), Some("The server did not answer"));
        assert_eq!(h.kinds(), ["list", "delta", "state", "query"]);
    }

    #[test]
    fn calendars_come_and_go() {
        let (p, h) = synced();
        h.cals.borrow_mut().extend(["work", "home"]);
        h.set_path("/cal/home/h.ics", &text("h", "H", OLD));
        // left by a calendar of before with the same id
        p.files.borrow_mut().insert("a1/c2".into(), vec![Item { href: "https://old.test/x.ics".into(), etag: "1".into(), raw: Some(text("x", "X", OLD)) }]);
        p.sync(&h);
        assert_eq!(p.titles(), ["A", "H"]);
        // "work" is gone: a new event for it, added meanwhile, is not lost
        *h.cals.borrow_mut() = vec!["home"];
        let p = std::rc::Rc::new(p);
        let q = p.clone();
        *h.during.borrow_mut() = Some(("list", Box::new(move || q.add("New"))));
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!(p.sync(&h).toasts, ["“New” could not be saved to work. It is kept on this phone."]);
        assert_eq!(p.titles(), ["H", "New"]);
        assert!(!p.files.borrow().contains_key(CAL));
    }

    #[test]
    fn a_failed_list_uses_the_known_calendars() {
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        h.fail("list", Fault::Status(500));
        assert_eq!(p.sync(&h).error.as_deref(), Some("The server did not answer"));
        assert_eq!(p.titles(), ["A", "B"]);
        assert_eq!(p.account().error, "The server did not answer", "the calendars came, the list did not");
        assert_eq!(p.sync(&h).error, None);
        assert_eq!(p.account().error, "");
        h.fail("list", Fault::Status(401));
        assert_eq!(p.sync(&h).error.as_deref(), Some("Wrong username or password"));
        assert_eq!(h.kinds(), ["list"]);
    }

    #[test]
    fn removed_or_erased_during_the_sync() {
        // while the server answers, and while the file is written
        for late in [false, true] {
            for remove in [true, false] {
                let (p, h) = synced();
                let p = std::rc::Rc::new(p);
                p.rename("A", "B");
                h.set("b", &text("b", "Other", OLD));
                let act = move |p: &Phone| {
                    let mut s = p.store.borrow_mut();
                    if remove {
                        let ids = s.remove_account("a1").cals;
                        drop(s);
                        p.forget(&ids);
                    } else {
                        s.data.wipe_calendar(false);
                        drop(s);
                        p.files.borrow_mut().clear();
                    }
                };
                let q = p.clone();
                *h.during.borrow_mut() = Some(("delta", Box::new(move || {
                    if late {
                        *q.saving.borrow_mut() = Some(Box::new(act));
                    } else {
                        act(&q);
                    }
                })));
                p.sync(&h);
                assert!(p.titles().is_empty(), "late {late} remove {remove}");
                assert!(p.files.borrow().is_empty(), "late {late} remove {remove}");
                assert!(p.queue().is_empty());
                if !remove {
                    assert_eq!((p.cal().sync_token.as_str(), p.account().last_sync), ("", 0));
                    p.sync(&h);
                    settled(&p, &h, &["B", "Other"]);
                }
            }
        }
        // while a change goes up
        let (p, h) = synced();
        let p = std::rc::Rc::new(p);
        p.rename("A", "B");
        let q = p.clone();
        *h.during.borrow_mut() = Some(("put", Box::new(move || {
            let ids = q.store.borrow_mut().remove_account("a1").cals;
            q.forget(&ids);
        })));
        assert!(p.sync(&h).toasts.is_empty());
        assert!(p.titles().is_empty() && p.files.borrow().is_empty());
    }

    #[test]
    fn stops_when_the_screen_goes_off() {
        let (p, h) = synced();
        p.rename("A", "B");
        p.add("New");
        p.left.set(2);
        let o = p.sync(&h);
        assert_eq!((h.kinds(), o.error), (vec!["list", "put"], None));
        assert_eq!(p.queue().len(), 1);
        assert_eq!(p.titles(), ["B", "New"]);
        p.left.set(1000);
        p.sync(&h);
        settled(&p, &h, &["B", "New"]);
    }

    #[test]
    fn hidden_calendars_are_not_read() {
        let (p, h) = synced();
        p.store.borrow_mut().data.account_cals[0].shown = false;
        p.sync(&h);
        assert_eq!(h.kinds(), ["list"]);
    }

    #[test]
    fn a_big_calendar_shows_what_is_near() {
        let day = |n: i64| (today() + Duration::days(n)).format("%Y%m%d").to_string();
        let items: Vec<Item> = (0..3500)
            .map(|i| Item { href: href(&i.to_string()), etag: "1".into(), raw: Some(text(&i.to_string(), "E", OLD).replace("20261228", &day(i % 480 - 80))) })
            .collect();
        let t = std::time::Instant::now();
        let window = crate::ctl_cal::window(today());
        let v = expand(&items[..1000], window, today());
        println!("expanding 1000 events: {:?}", t.elapsed());
        assert_eq!(v.len(), 1000);
        let v = expand(&items, window, today());
        assert_eq!(v.len(), cap());
        let away = |e: &IcsEvent| (e.date.parse::<NaiveDate>().unwrap() - today()).num_days().abs();
        let most = v.iter().map(|(_, e)| away(e)).max().unwrap();
        assert!(v.iter().any(|(_, e)| away(e) == 0) && most < 399, "{most}");
    }

    // ---- the event sheet ----

    fn save(time: &str, title: &str, remind: Option<i32>, cal: &str) -> Change {
        Change::Save { time: Some(time.into()), title: Some(title.into()), remind, cal: Some(cal.into()) }
    }

    #[test]
    fn the_end_moves_with_the_start() {
        assert_eq!(moved_end("09:00", "10:30", "14:00"), "15:30");
        assert_eq!(moved_end("09:00", "12:00", "22:00"), "23:59", "not into the next day");
        assert_eq!(moved_end("09:00", "", "14:00"), "");
        let (p, h) = synced();
        assert_eq!(p.change("A", save("14:00", "A", None, CAL)), Applied::Done);
        assert_eq!((p.event("A").time.as_str(), p.event("A").end.as_str()), ("14:00", "15:00"));
        p.sync(&h);
        assert_eq!((p.event("A").time.as_str(), p.event("A").end.as_str()), ("14:00", "15:00"));
    }

    #[test]
    fn all_day_and_alarms_stay_as_they_are() {
        let (p, h) = synced();
        let alarm = "BEGIN:VALARM\r\nTRIGGER;VALUE=DATE-TIME:20261227T080000Z\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT";
        h.set("a", &text("a", "Day", LATER).replace("DTSTART:20261228T090000", "DTSTART;VALUE=DATE:20261228").replace("DTEND:20261228T100000", "DTEND;VALUE=DATE:20261229").replace("END:VEVENT", alarm));
        p.sync(&h);
        assert_eq!(p.change("Day", save("00:00", "Free", None, CAL)), Applied::Done);
        p.sync(&h);
        let raw = h.raw("a").unwrap();
        assert!(raw.contains("DTSTART;VALUE=DATE:20261228\r\n") && raw.contains("TRIGGER;VALUE=DATE-TIME:20261227T080000Z") && raw.contains("SUMMARY:Free"));
        assert!(p.event("Free").all_day);
    }

    #[test]
    fn moving_between_calendars() {
        let (p, h) = synced();
        h.cals.borrow_mut().extend(["work", "home"]);
        p.sync(&h);
        // to another one: with all its lines, the new one first
        assert_eq!(p.change("A", save("09:00", "A2", None, "a1/c2")), Applied::Done);
        assert_eq!(p.titles(), ["A2"]);
        p.sync(&h);
        assert_eq!(h.kinds()[..3], ["list", "put", "delete"]);
        settled(&p, &h, &["A2"]);
        let (path, (_, raw)) = h.items.borrow().iter().next().map(|(a, b)| (a.clone(), b.clone())).unwrap();
        assert!(path.starts_with("/cal/home/") && raw.contains("X-NOTE:keep me") && !raw.contains("UID:a\r\n"));
        // to the phone, and back
        assert_eq!(p.change("A2", save("09:00", "A3", None, "")), Applied::Done);
        p.sync(&h);
        assert!(h.items.borrow().is_empty());
        assert_eq!((p.titles(), p.event("A3").cal.as_str()), (vec!["A3".to_string()], ""));
        assert_eq!(p.change("A3", save("09:00", "A4", None, CAL)), Applied::Done);
        p.sync(&h);
        settled(&p, &h, &["A4"]);
    }

    #[test]
    fn every_kind_of_single_event_can_be_changed() {
        let base = text("a", "A", OLD);
        let kinds = [
            base.replace("DTSTART:20261228T090000", "DTSTART;VALUE=DATE:20261228").replace("DTEND:20261228T100000", "DTEND;VALUE=DATE:20261229"),
            base.replace("DTEND:20261228T100000\r\n", ""),
            base.replace("DTEND:20261228T100000", "DURATION:PT45M"),
            base.replace("20261228T090000", "20261228T090000Z").replace("20261228T100000", "20261228T100000Z"),
            base.replace("SUMMARY:A", "SUMMARY:  A\\, b \\n c  \r\nLOCATION: Here "),
            base.replace("SUMMARY:A\r\n", ""),
            base.replace("X-NOTE:keep me", "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT17M\r\nEND:VALARM"),
        ];
        for raw in kinds {
            let (p, h) = (Phone::new(), Server::default());
            h.set("a", &raw);
            p.sync(&h);
            let e = p.store.borrow().data.events[0].clone();
            assert_eq!(p.save_opened(&e, &e.time, "New", CAL), Ok(Applied::Done), "{raw}");
            assert!(p.sync(&h).toasts.is_empty());
            settled(&p, &h, &["New"]);
        }
    }

    #[test]
    fn what_cannot_be_changed_stays() {
        let (p, _h) = synced();
        let before = (p.titles(), p.queue());
        // no text for it on the phone
        let files = p.files.replace(HashMap::new());
        assert_eq!(p.change("A", save("09:00", "B", None, CAL)), Applied::Refused);
        assert_eq!(p.change("A", Change::Delete), Applied::Refused);
        // not that event's text
        p.files.borrow_mut().insert(CAL.into(), vec![Item { href: href("a"), etag: "1".into(), raw: Some(text("other", "A", OLD)) }]);
        assert_eq!(p.change("A", save("09:00", "B", None, CAL)), Applied::Stale);
        *p.files.borrow_mut() = files;
        // a calendar that is not there
        assert_eq!(p.change("A", save("09:00", "B", None, "a9/c9")), Applied::Refused);
        // read only
        p.store.borrow_mut().data.account_cals[0].writable = false;
        assert_eq!(p.change("A", save("09:00", "B", None, CAL)), Applied::Refused);
        assert_eq!(p.change("A", Change::Delete), Applied::Refused);
        assert!(!add_event(&mut p.store.borrow_mut(), CAL, "2026-12-29", "09:00", "N", 30, ZONE, LATER));
        assert_eq!((p.titles(), p.queue()), before);
    }

    #[test]
    fn a_change_worked_out_on_old_ground_is_done_again() {
        let (p, _h) = synced();
        let e = p.event("A");
        let base = p.files.borrow()[CAL][0].clone();
        let Prepared::Ready(ready) = prepare(&e, Some(&(base.etag, base.raw.unwrap())), &save("09:00", "Slow", None, CAL), None, ZONE, LATER, false) else { panic!() };
        p.rename("A", "Quick");
        assert_eq!(commit(&mut p.store.borrow_mut(), &e, &None, *ready), Applied::Stale);
        assert_eq!(p.titles(), ["Quick"]);
    }

    #[test]
    fn a_calendar_gone_at_the_last_moment() {
        // `queue` says no: the event stays as it was
        let (p, _h) = synced();
        let e = p.event("A");
        let Prepared::Ready(ready) = prepare(&e, Some(&("\"v1\"".into(), text("a", "A", OLD))), &save("09:00", "B", None, CAL), None, ZONE, LATER, false) else { panic!() };
        p.store.borrow_mut().data.account_cals.clear();
        assert_eq!(commit(&mut p.store.borrow_mut(), &e, &None, *ready), Applied::Refused);
        assert_eq!(p.titles(), ["A"]);
    }

    // ---- the sheet stays open while a sync runs ----

    /// "A" opened, then the server has `raw` (None: deleted) and a sync ran
    fn opened_then<'a>(raw: Option<String>) -> (Phone, Server<'a>, Event) {
        let (p, h) = synced();
        let was = p.event("A");
        match raw {
            Some(r) => {
                h.set("a", &r);
            }
            None => h.drop_item("a"),
        }
        p.sync(&h);
        (p, h, was)
    }
    fn at(raw: String, from: &str, to: &str) -> String {
        raw.replace("20261228T090000", from).replace("20261228T100000", to)
    }

    #[test]
    fn a_time_changed_on_the_server_stays_when_only_the_title_was_touched() {
        let (p, h, was) = opened_then(Some(at(text("a", "A", LATER), "20261228T140000", "20261228T150000")));
        assert_eq!(p.save_opened(&was, "09:00", "Mine", CAL), Ok(Applied::Done));
        assert_eq!((p.event("Mine").time.as_str(), p.event("Mine").end.as_str()), ("14:00", "15:00"));
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["Mine"]);
        assert!(h.raw("a").unwrap().contains("T140000"));
    }

    #[test]
    fn the_same_thing_changed_on_both_sides() {
        let (p, h, was) = opened_then(Some(text("a", "Theirs", LATER)));
        assert_eq!(p.save_opened(&was, "09:00", "Mine", CAL), Err(Found::Conflict));
        assert_eq!(p.save_opened(&was, "11:00", "Mine", CAL), Err(Found::Conflict));
        assert!(p.queue().is_empty());
        settled(&p, &h, &["Theirs"]);
        // to the same: no conflict
        assert_eq!(p.save_opened(&was, "11:00", "Theirs", CAL), Ok(Applied::Done));
        p.sync(&h);
        settled(&p, &h, &["Theirs"]);
        assert_eq!(p.event("Theirs").time, "11:00");
    }

    #[test]
    fn different_things_changed_on_both_sides() {
        let (p, h, was) = opened_then(Some(text("a", "Theirs", LATER).replace("X-NOTE", "LOCATION:Hall\r\nX-NOTE")));
        assert_eq!(p.save_opened(&was, "11:00", "A", CAL), Ok(Applied::Done));
        p.sync(&h);
        let e = p.event("Theirs");
        assert_eq!((e.time.as_str(), e.end.as_str(), e.place.as_str()), ("11:00", "12:00", "Hall"));
        settled(&p, &h, &["Theirs"]);
    }

    #[test]
    fn moved_to_another_day_while_open() {
        let (p, h, was) = opened_then(Some(text("a", "A", LATER).replace("20261228T", "20261230T")));
        assert_ne!(p.event("A").id, was.id);
        assert_eq!(p.save_opened(&was, "09:00", "Mine", CAL), Ok(Applied::Done));
        p.sync(&h);
        settled(&p, &h, &["Mine"]);
        assert_eq!(p.event("Mine").date, "2026-12-30");
    }

    #[test]
    fn deleted_while_open() {
        let (p, h, was) = opened_then(None);
        // another event comes: it does not get the old one's place
        h.set("b", &text("b", "Other", OLD));
        p.sync(&h);
        assert_eq!(p.save_opened(&was, "09:00", "Mine", CAL), Err(Found::Gone));
        assert_eq!(p.change_opened(&was, Change::Delete), Err(Found::Gone));
        settled(&p, &h, &["Other"]);
    }

    #[test]
    fn delete_only_what_was_seen() {
        let (p, h, was) = opened_then(Some(at(text("a", "A", LATER), "20261228T140000", "20261228T150000")));
        assert_eq!(p.change_opened(&was, Change::Delete), Err(Found::Conflict));
        settled(&p, &h, &["A"]);
    }

    #[test]
    fn a_new_event_refused_while_open() {
        let (p, h) = synced();
        p.add("New");
        let was = p.event("New");
        h.fail("put", Fault::Status(403));
        p.sync(&h);
        assert_eq!(p.save_opened(&was, "09:00", "Newer", CAL), Ok(Applied::Done));
        assert_eq!(p.event("Newer").cal, "", "it is the phone's now, and only the title was touched");
    }

    #[test]
    fn nothing_touched() {
        let (p, _h) = synced();
        let e = p.event("A");
        assert_eq!(Change::touched(&e, "09:00", " A ", None, CAL), None);
        assert_eq!(Change::touched(&e, "09:00", "B", None, CAL), Some(Change::Save { time: None, title: Some("B".into()), remind: None, cal: None }));
        assert_eq!(Change::touched(&Event { all_day: true, time: String::new(), ..e }, "00:00", "A", None, CAL), None);
    }

    #[test]
    fn a_file_ahead_of_the_list() {
        let (p, _h) = synced();
        p.files.borrow_mut().get_mut(CAL).unwrap()[0] = Item { href: href("a"), etag: "\"v2\"".into(), raw: Some(text("a", "Theirs", LATER)) };
        assert_eq!(p.change("A", save("11:00", "A", None, CAL)), Applied::Stale);
        assert_eq!(p.change("A", Change::Delete), Applied::Stale);
        assert_eq!((p.titles(), p.queue().len()), (vec!["A".to_string()], 0));
    }

    // ---- moves ----

    const HOME_CAL: &str = "a1/c2";

    /// "A" in work, and a second calendar "home"
    fn two_calendars<'a>() -> (Phone, Server<'a>) {
        let (p, h) = synced();
        h.cals.borrow_mut().extend(["work", "home"]);
        p.sync(&h);
        (p, h)
    }
    /// ...and one of another account, "shared"
    fn two_accounts<'a>() -> (Phone, Server<'a>) {
        let (p, h) = synced();
        {
            let mut s = p.store.borrow_mut();
            s.add_account(Account { kind: "caldav".into(), home: "https://dav.example.test/cal2/".into(), cal: true, ..Default::default() });
        }
        p.sync_as(&h, "a2");
        assert_eq!(p.store.borrow().data.account_cals[1].id, "a2/c2");
        (p, h)
    }
    fn move_to(p: &Phone, title: &str, cal: &str) {
        let was = p.event(title);
        assert_eq!(p.save_opened(&was, &was.time, title, cal), Ok(Applied::Done));
    }
    fn there(h: &Server) -> Vec<String> {
        h.items.borrow().keys().map(|k| k.rsplit_once('/').unwrap().0.to_string()).collect()
    }

    #[test]
    fn a_refused_move_is_undone() {
        for status in [403, 404] {
            let (p, h) = two_calendars();
            let before = p.event("A");
            move_to(&p, "A", HOME_CAL);
            h.fail("put", Fault::Status(status));
            assert_eq!(p.sync(&h).toasts, ["“A” could not be moved to home. It is back in work."]);
            assert_eq!(h.count("delete"), 0);
            settled(&p, &h, &["A"]);
            assert_eq!(p.event("A"), before);
            p.sync(&h);
            settled(&p, &h, &["A"]);
        }
    }

    #[test]
    fn a_move_waits_for_its_copy() {
        let (p, h) = two_calendars();
        move_to(&p, "A", HOME_CAL);
        h.fail("put", Fault::Status(500));
        p.sync(&h);
        assert_eq!((h.count("delete"), p.queue().len(), there(&h)), (0, 2, vec!["/cal/work".to_string()]));
        assert_eq!(p.titles(), ["A"]);
        // changed once more: a new number in the queue, the same copy
        p.rename("A", "A2");
        h.fail("put", Fault::Status(500));
        p.sync(&h);
        assert_eq!((h.count("delete"), p.titles()), (0, vec!["A2".to_string()]));
        p.sync(&h);
        settled(&p, &h, &["A2"]);
        assert_eq!(there(&h), ["/cal/home"]);
    }

    #[test]
    fn a_move_to_another_account() {
        let (p, h) = two_accounts();
        move_to(&p, "A", "a2/c2");
        p.sync(&h);
        assert_eq!(h.count("delete"), 0, "the copy is not there yet");
        h.fail("put", Fault::Status(503));
        assert!(p.sync_as(&h, "a2").more.is_empty());
        p.sync(&h);
        assert_eq!((h.count("delete"), there(&h)), (0, vec!["/cal/work".to_string()]));
        let o = p.sync_as(&h, "a2");
        assert_eq!(o.more.into_iter().collect::<Vec<_>>(), ["a1"], "now that one can go");
        p.sync(&h);
        settled(&p, &h, &["A"]);
        assert_eq!(there(&h), ["/cal2/shared"]);
        // refused there
        move_to(&p, "A", CAL);
        h.fail("put", Fault::Status(403));
        p.sync(&h);
        p.sync_as(&h, "a2");
        settled(&p, &h, &["A"]);
        assert_eq!((there(&h), p.event("A").cal), (vec!["/cal2/shared".to_string()], "a2/c2".to_string()));
    }

    #[test]
    fn deleted_after_a_move() {
        // before the copy was sent, and with its answer lost
        for lost in [false, true] {
            let (p, h) = two_calendars();
            move_to(&p, "A", HOME_CAL);
            if lost {
                h.fail("put", Fault::Lost);
                p.sync(&h);
            }
            p.delete("A");
            assert!(p.sync(&h).toasts.is_empty());
            settled(&p, &h, &[]);
        }
    }

    #[test]
    fn moved_again_before_the_copy_was_sent() {
        for (sent, refused) in [(false, false), (false, true), (true, false), (true, true)] {
            let (p, h) = two_accounts();
            h.cals.borrow_mut().extend(["work", "home"]);
            p.sync(&h);
            let home = p.store.borrow().data.account_cals.iter().find(|c| c.name == "home").unwrap().id.clone();
            move_to(&p, "A", &home);
            if sent {
                h.fail("put", Fault::Status(500));
                p.sync(&h);
            }
            move_to(&p, "A", "a2/c2");
            if refused {
                h.fail("put", Fault::Status(403));
            }
            p.sync_as(&h, "a2");
            p.sync(&h);
            settled(&p, &h, &["A"]);
            let end = match (sent, refused) {
                (_, false) => "/cal2/shared",
                // back to where it was before: the first move goes on
                (true, true) => "/cal/home",
                (false, true) => "/cal/work",
            };
            assert_eq!(there(&h), [end], "sent {sent} refused {refused}");
        }
    }

    #[test]
    fn moved_then_taken_back_to_the_phone() {
        let (p, h) = two_calendars();
        move_to(&p, "A", HOME_CAL);
        move_to(&p, "A", "");
        p.sync(&h);
        assert!(there(&h).is_empty() && p.queue().is_empty());
        assert_eq!((p.titles(), p.event("A").cal.as_str()), (vec!["A".to_string()], ""));
        // and from the phone to a calendar that says no
        move_to(&p, "A", HOME_CAL);
        h.fail("put", Fault::Status(403));
        assert_eq!(p.sync(&h).toasts, ["“A” could not be saved to home. It is kept on this phone."]);
        assert_eq!((p.titles(), p.event("A").cal.as_str()), (vec!["A".to_string()], ""));
    }

    #[test]
    fn moved_to_a_calendar_that_goes_away() {
        let (p, h) = two_calendars();
        move_to(&p, "A", HOME_CAL);
        *h.cals.borrow_mut() = vec!["work"];
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!(p.sync(&h).toasts, ["“A” could not be moved to home. It is back in work."]);
        settled(&p, &h, &["A"]);
        // the account is removed on the phone
        let (p, h) = two_accounts();
        move_to(&p, "A", "a2/c2");
        let _ = p.store.borrow_mut().remove_account("a2");
        assert_eq!(p.event("A").cal, CAL);
        p.sync(&h);
        settled(&p, &h, &["A"]);
    }

    #[test]
    fn a_moved_copy_gets_a_new_address() {
        let (p, h) = two_calendars();
        move_to(&p, "A", HOME_CAL);
        let path = url::Url::parse(&p.event("A").href).unwrap().path().to_string();
        h.set_path(&path, &text("other", "Other", OLD));
        h.fail("put", Fault::None);
        // taken, and the second try does not get there
        h.fail("put", Fault::Status(500));
        p.sync(&h);
        assert_eq!(h.count("delete"), 0);
        p.sync(&h);
        settled(&p, &h, &["A", "Other"]);
        assert_eq!(there(&h), ["/cal/home", "/cal/home"]);
    }

    #[test]
    fn the_phones_own_event_comes_back_when_the_account_is_removed() {
        for steps in 0..3 {
            let (p, _h) = two_calendars();
            p.store.borrow_mut().add_event_full("2026-12-29", "09:00", "Mine", 30);
            move_to(&p, "Mine", CAL);
            if steps > 0 {
                p.rename("Mine", "Mine 2");
            }
            if steps > 1 {
                move_to(&p, "Mine 2", HOME_CAL);
            }
            p.add("New");
            let back = p.store.borrow_mut().remove_account("a1").back;
            let title = if steps == 0 { "Mine" } else { "Mine 2" };
            assert_eq!(back, [p.event(title)]);
            assert_eq!(p.titles(), [title], "what was made in the account goes with it");
            let e = p.event(title);
            assert_eq!((e.cal.as_str(), e.href.as_str()), ("", ""));
            assert!(p.queue().is_empty());
        }
        // once it is on the server it is the account's
        let (p, h) = two_calendars();
        p.store.borrow_mut().add_event_full("2026-12-29", "09:00", "Mine", 30);
        move_to(&p, "Mine", CAL);
        p.sync(&h);
        p.rename("Mine", "Mine 2");
        let _ = p.store.borrow_mut().remove_account("a1");
        assert!(p.titles().is_empty());
    }

    #[test]
    fn a_refused_move_keeps_the_edit_before_it() {
        let (p, h) = two_calendars();
        p.rename("A", "B");
        move_to(&p, "B", HOME_CAL);
        h.fail("put", Fault::Status(403));
        assert_eq!(p.sync(&h).toasts.len(), 1);
        p.sync(&h);
        settled(&p, &h, &["B"]);
        assert_eq!(there(&h), ["/cal/work"]);
    }

    #[test]
    fn moved_while_its_edit_is_on_the_way() {
        for refused in [false, true] {
            let (p, h) = two_calendars();
            let p = std::rc::Rc::new(p);
            p.rename("A", "B");
            let q = p.clone();
            *h.during.borrow_mut() = Some(("put", Box::new(move || move_to(&q, "B", HOME_CAL))));
            if refused {
                h.fail("put", Fault::None);
                h.fail("put", Fault::Status(403));
            }
            p.sync(&h);
            p.sync(&h);
            settled(&p, &h, &["B"]);
            assert_eq!(there(&h), [if refused { "/cal/work" } else { "/cal/home" }]);
        }
    }

    #[test]
    fn edits_made_with_or_after_a_move_go_up_where_it_was() {
        // (the Save that moves it, one after it), and what it is in the end
        let ways = [
            (("09:00", "A"), Some(("09:00", "A2")), ("09:00", "10:00", "A2")),
            (("09:00", "A"), Some(("14:00", "A")), ("14:00", "15:00", "A")),
            (("14:00", "A2"), None, ("14:00", "15:00", "A2")),
            (("14:00", "A"), Some(("14:00", "A3")), ("14:00", "15:00", "A3")),
        ];
        for ((time, title), after, (start, end, last)) in ways {
            for before in [false, true] {
                for gone in [false, true] {
                    let (p, h) = two_calendars();
                    let mut was = p.event("A");
                    if before {
                        // an edit that was waiting already, of the reminder
                        assert_eq!(p.change("A", Change::Save { time: None, title: None, remind: Some(60), cal: None }), Applied::Done);
                        was = p.event("A");
                    }
                    assert_eq!(p.save_opened(&was, time, title, HOME_CAL), Ok(Applied::Done));
                    if let Some((time, new)) = after {
                        let was = p.event(title);
                        assert_eq!(p.save_opened(&was, time, new, HOME_CAL), Ok(Applied::Done));
                    }
                    if gone {
                        *h.cals.borrow_mut() = vec!["work"];
                        assert!(p.sync(&h).toasts.is_empty());
                    } else {
                        h.fail("put", Fault::Status(403));
                    }
                    assert_eq!(p.sync(&h).toasts, [format!("“{last}” could not be moved to home. It is back in work.")]);
                    let e = p.event(last);
                    assert_eq!((e.cal.as_str(), e.href.as_str(), e.uid.as_str(), e.time.as_str(), e.end.as_str()), (CAL, was.href.as_str(), "a", start, end));
                    settled(&p, &h, &[last]);
                    assert_eq!(there(&h), ["/cal/work"]);
                    let raw = h.raw("a").unwrap();
                    assert!(raw.contains(&format!("T{}00", start.replace(':', ""))) && raw.contains("X-NOTE:keep me") && raw.contains("UID:a\r\n"));
                    assert_eq!(raw.contains("PT1H") || raw.contains("PT60M"), before, "{raw}");
                    assert_eq!(h.count("delete"), 0);
                }
            }
        }
    }

    #[test]
    fn an_edit_after_a_move_to_another_account() {
        for removed in [false, true] {
            let (p, h) = two_accounts();
            move_to(&p, "A", "a2/c2");
            p.rename("A", "A2");
            if removed {
                let r = p.store.borrow_mut().remove_account("a2");
                assert_eq!(r.cals, ["a2/c2"]);
                assert_eq!(r.back, [p.event("A2")]);
            } else {
                h.fail("put", Fault::Status(403));
                let o = p.sync_as(&h, "a2");
                assert_eq!(o.more.into_iter().collect::<Vec<_>>(), ["a1"], "the edit can go up there");
            }
            assert_eq!(p.event("A2").cal, CAL);
            assert!(p.sync(&h).toasts.is_empty());
            settled(&p, &h, &["A2"]);
        }
    }

    #[test]
    fn an_edit_after_the_second_of_two_moves() {
        let (p, h) = two_accounts();
        h.cals.borrow_mut().extend(["work", "home"]);
        p.sync(&h);
        let home = p.store.borrow().data.account_cals.iter().find(|c| c.name == "home").unwrap().id.clone();
        move_to(&p, "A", &home);
        h.fail("put", Fault::Status(500));
        p.sync(&h);
        move_to(&p, "A", "a2/c2");
        p.rename("A", "A2");
        h.fail("put", Fault::Status(403));
        p.sync_as(&h, "a2");
        assert_eq!(p.event("A2").cal, home);
        p.sync(&h);
        settled(&p, &h, &["A2"]);
        assert_eq!(there(&h), ["/cal/home"]);
    }

    #[test]
    fn an_edit_after_a_second_move_made_while_the_first_was_on_its_way() {
        for refused in [false, true] {
            let (p, h) = two_accounts();
            h.cals.borrow_mut().extend(["work", "home"]);
            p.sync(&h);
            let home = p.store.borrow().data.account_cals.iter().find(|c| c.name == "home").unwrap().id.clone();
            let p = std::rc::Rc::new(p);
            move_to(&p, "A", &home);
            // the copy gets to "home", and is moved on before the answer
            let q = p.clone();
            *h.during.borrow_mut() = Some(("put", Box::new(move || move_to(&q, "A", "a2/c2"))));
            p.sync(&h);
            p.rename("A", "A2");
            h.fail("put", Fault::Status(403));
            p.sync_as(&h, "a2");
            let e = p.event("A2");
            assert_eq!(e.cal, home, "one step back, with the edit");
            assert!(p.queue().iter().all(|w| w.moved.is_none()), "the event is safe in home: the original in work can go");
            if refused {
                h.fail("put", Fault::Status(403));
            }
            p.sync(&h);
            p.sync(&h);
            settled(&p, &h, &[if refused { "A" } else { "A2" }]);
            assert_eq!(there(&h), ["/cal/home"], "refused {refused}");
        }
    }

    #[test]
    fn an_edit_with_the_move_while_another_is_on_its_way() {
        for shy in [false, true] {
            let (p, h) = two_calendars();
            h.shy.set(shy);
            let p = std::rc::Rc::new(p);
            p.rename("A", "B");
            let q = p.clone();
            *h.during.borrow_mut() = Some(("put", Box::new(move || {
                let was = q.event("B");
                assert_eq!(q.save_opened(&was, "14:00", "B2", HOME_CAL), Ok(Applied::Done));
            })));
            h.fail("put", Fault::None);
            h.fail("put", Fault::Status(403));
            assert_eq!(p.sync(&h).toasts.len(), 1);
            settled(&p, &h, &["B2"]);
            assert!(h.raw("a").unwrap().contains("T140000"));
        }
    }

    #[test]
    fn a_server_copy_changed_during_an_undone_move_wins() {
        let (p, h) = two_calendars();
        move_to(&p, "A", HOME_CAL);
        p.rename("A", "A2");
        h.set("a", &text("a", "Theirs", LATER));
        h.fail("put", Fault::Status(403));
        assert_eq!(p.sync(&h).toasts.len(), 2);
        settled(&p, &h, &["Theirs"]);
    }

    #[test]
    fn the_phones_event_keeps_edits_made_after_the_move() {
        let (p, h) = two_calendars();
        p.store.borrow_mut().add_event_full("2026-12-29", "09:00", "Mine", 30);
        let was = p.event("Mine");
        assert_eq!(p.save_opened(&was, "11:00", "Mine 2", CAL), Ok(Applied::Done));
        p.rename("Mine 2", "Mine 3");
        h.fail("put", Fault::Status(403));
        p.sync(&h);
        let e = p.event("Mine 3");
        assert_eq!((e.cal.as_str(), e.time.as_str()), ("", "11:00"));
    }

    // ---- whose version is it ----

    /// Another client moves the event, or adds a note, and leaves SEQUENCE
    /// and DTSTAMP alone
    fn foreign(h: &Server, from: &str, to: &str) {
        let raw = h.raw("a").unwrap();
        assert!(raw.contains(from), "{raw}");
        h.set("a", &raw.replace(from, to));
    }

    #[test]
    fn a_foreign_edit_with_our_version_is_not_ours() {
        for what in ["retry", "edit", "delete"] {
            for theirs in [("T140000", "T160000"), ("SUMMARY:B", "SUMMARY:Theirs")] {
                let (p, h) = synced();
                let was = p.event("A");
                assert_eq!(p.save_opened(&was, "14:00", "B", CAL), Ok(Applied::Done));
                h.fail("put", Fault::Lost);
                p.sync(&h);
                foreign(&h, theirs.0, theirs.1);
                match what {
                    "edit" => p.rename("B", "C"),
                    "delete" => p.delete("B"),
                    _ => {}
                }
                assert_eq!(p.sync(&h).toasts.len(), 1, "{what}");
                settled(&p, &h, &[if theirs.0 == "T140000" { "B" } else { "Theirs" }]);
                assert!(h.raw("a").unwrap().contains(theirs.1), "{what}");
                assert_eq!(p.event(if theirs.0 == "T140000" { "B" } else { "Theirs" }).time, if theirs.0 == "T140000" { "16:00" } else { "14:00" });
            }
        }
    }

    #[test]
    fn a_delete_never_takes_somebodys_notes_along() {
        for line in ["DESCRIPTION:bring the keys", "ATTENDEE;CN=Bo:mailto:bo@example.test"] {
            for lost in [false, true] {
                let (p, h) = synced();
                if lost {
                    p.rename("A", "B");
                    h.fail("put", Fault::Lost);
                    p.sync(&h);
                }
                let title = if lost { "B" } else { "A" };
                foreign(&h, "X-NOTE", &format!("{line}\r\nX-NOTE"));
                p.delete(title);
                assert_eq!(p.sync(&h).toasts, [format!("“{title}” was changed on the server. The server copy is kept.")]);
                settled(&p, &h, &[title]);
                assert!(h.raw("a").unwrap().contains(line));
            }
        }
        // an edit goes onto their text: nothing is lost
        let (p, h) = synced();
        foreign(&h, "X-NOTE", "DESCRIPTION:bring the keys\r\nX-NOTE");
        p.rename("A", "B");
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["B"]);
        assert!(h.raw("a").unwrap().contains("DESCRIPTION:bring the keys"));
    }

    #[test]
    fn only_an_edit_goes_by_what_the_user_sees() {
        // the server put its own stamp on what we sent, the answer was lost
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        foreign(&h, "SEQUENCE:1", "SEQUENCE:7");
        p.delete("B");
        assert_eq!(p.sync(&h).toasts.len(), 1);
        settled(&p, &h, &["B"]);
    }

    #[test]
    fn our_own_version_and_always_412_is_told_once() {
        for delete in [false, true] {
            let (p, h) = synced();
            let kind = if delete { "delete" } else { "put" };
            if delete {
                p.delete("A");
            } else {
                p.rename("A", "B");
            }
            let mut told = Vec::new();
            for _ in 0..3 {
                h.fail(kind, Fault::Status(412));
                h.fail(kind, Fault::Status(412));
                told.extend(p.sync(&h).toasts);
                assert_eq!(p.queue().len(), 1);
            }
            let text = if delete { "The server does not delete “A” yet. It is tried again." } else { "The server does not take “B” yet. It is kept on this phone and tried again." };
            assert_eq!(told, [text]);
            p.sync(&h);
            settled(&p, &h, if delete { &[] } else { &["B"] });
        }
    }

    #[test]
    fn a_file_with_somebody_elses_version_is_no_proof() {
        let (p, h) = synced();
        p.files.borrow_mut().get_mut(CAL).unwrap()[0].etag.clear();
        p.rename("A", "Mine");
        // a sync brought theirs into the file while the change waited
        let raw = text("a", "Theirs", LATER);
        h.set("a", &raw);
        p.files.borrow_mut().get_mut(CAL).unwrap()[0].raw = Some(raw);
        assert_eq!(p.sync(&h).toasts.len(), 1);
        settled(&p, &h, &["Theirs"]);
        // the same for a delete
        p.files.borrow_mut().get_mut(CAL).unwrap()[0].etag.clear();
        p.delete("Theirs");
        h.set("a", &text("a", "Newest", "20261226T130000Z"));
        assert_eq!(p.sync(&h).toasts.len(), 1);
        settled(&p, &h, &["Newest"]);
    }

    #[test]
    fn a_weak_etag_is_none() {
        let edit = put("a", "W/\"1\"", false);
        let h = Script::new(&[(204, "")]);
        upload(&h, URL, &edit);
        assert_eq!(h.1.borrow()[0].header("If-Match"), "*");
        let (p, h) = synced();
        p.files.borrow_mut().get_mut(CAL).unwrap()[0].etag = "W/\"v1\"".into();
        p.rename("A", "B");
        p.sync(&h);
        assert_eq!(h.kinds()[..3], ["list", "get", "put"]);
        settled(&p, &h, &["B"]);
    }

    #[test]
    fn our_own_version_with_the_servers_stamp() {
        let (p, h) = synced();
        p.rename("A", "B");
        h.fail("put", Fault::Lost);
        p.sync(&h);
        // the server wrote its own stamp and number on what we sent
        let raw = h.raw("a").unwrap();
        let v = ics::version(&raw, "a").unwrap();
        let stamp = v.rsplit(' ').next().unwrap().to_string();
        h.set("a", &raw.replace(&stamp, "20270101T000000Z").replace("SEQUENCE:1", "SEQUENCE:7"));
        p.rename("B", "C");
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["C"]);
    }

    #[test]
    fn no_etag_and_somebody_else_between_two_edits() {
        let (p, h) = synced();
        let (p, h) = (std::rc::Rc::new(p), std::rc::Rc::new(h));
        h.shy.set(true);
        p.rename("A", "B");
        let (q, srv) = (p.clone(), h.clone());
        *h.during.borrow_mut() = Some(("put", Box::new(move || {
            q.rename("B", "C");
            // same event for us, one line more
            let raw = srv.raw("a").unwrap();
            srv.set("a", &raw.replace("X-NOTE", "X-MORE:1\r\nX-NOTE").replace("SEQUENCE:1", "SEQUENCE:2"));
        })));
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["C"]);
        assert!(h.raw("a").unwrap().contains("X-MORE:1"));
    }

    // ---- what stops an account ----

    #[test]
    fn one_bad_item_does_not_hold_up_the_rest() {
        for status in [500, 502, 423] {
            let (p, h) = synced();
            p.rename("A", "B");
            p.add("New");
            h.set("c", &text("c", "Theirs", OLD));
            h.fail("put", Fault::Status(status));
            let o = p.sync(&h);
            assert_eq!(o.error.as_deref(), Some("The server did not answer"));
            assert_eq!(p.account().error, "The server did not answer");
            assert_eq!((h.count("put"), p.queue().len()), (2, 1));
            assert_eq!(p.titles(), ["B", "New", "Theirs"]);
            assert_eq!(p.sync(&h).error, None);
            settled(&p, &h, &["B", "New", "Theirs"]);
        }
    }

    #[test]
    fn a_failed_read_keeps_one_item_only() {
        let (p, h) = synced();
        p.rename("A", "Mine");
        p.add("New");
        h.set("a", &text("a", "Theirs", LATER));
        h.fail("get", Fault::Status(500));
        let o = p.sync(&h);
        assert!(o.toasts.is_empty() && o.error.is_some());
        assert_eq!((h.count("put"), p.queue().len(), p.titles()), (2, 1, vec!["Mine".to_string(), "New".to_string()]));
        p.sync(&h);
        settled(&p, &h, &["New", "Theirs"]);
    }

    #[test]
    fn a_connection_that_breaks_twice_is_gone() {
        let (p, h) = synced();
        for t in ["N1", "N2", "N3"] {
            p.add(t);
        }
        h.fail("put", Fault::Lost);
        h.fail("put", Fault::Lost);
        assert!(p.sync(&h).error.is_some());
        assert_eq!(h.kinds(), ["list", "put", "put"]);
        assert_eq!(p.queue().len(), 3);
        p.sync(&h);
        settled(&p, &h, &["A", "N1", "N2", "N3"]);
    }

    // ---- calendars that go away, and the rest ----

    #[test]
    fn changes_for_a_calendar_that_is_gone() {
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        h.set("c", &text("c", "C", OLD));
        p.sync(&h);
        p.rename("A", "A2");
        p.delete("B");
        *h.cals.borrow_mut() = vec!["home"];
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!(p.sync(&h).toasts, ["The calendar of “A2” is no longer on the server. The event is kept on this phone.", "“B” could not be removed from work: that calendar is no longer on the server."]);
        assert_eq!((p.titles(), p.event("A2").cal.as_str()), (vec!["A2".to_string()], ""));
        assert!(p.queue().is_empty());
    }

    // ---- nothing new ----

    #[test]
    fn nothing_new_is_no_work() {
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        h.cals.borrow_mut().extend(["work", "home"]);
        for _ in 0..2 {
            p.sync(&h);
        }
        let did = |f: &dyn Fn()| {
            let saves = p.store.borrow().saves.get();
            (p.writes.set(0), p.shows.set(0));
            f();
            (p.store.borrow().saves.get() - saves, p.writes.get(), p.shows.get())
        };
        assert_eq!(did(&|| assert!(p.sync(&h).error.is_none())), (1, 0, 0), "only when it was");
        assert!(p.account().last_sync > 1000);
        // the new token alone
        h.log.borrow_mut().push("/other/x.ics".into());
        let token = p.cal().sync_token;
        let (saves, writes, shows) = did(&|| assert!(p.sync(&h).error.is_none()));
        assert_ne!(p.cal().sync_token, token);
        assert!(saves <= 3 && (writes, shows) == (0, 0), "{saves} {writes} {shows}");
        // another zone, another day: the times and the window are others
        let again = |zone: &str, day: &str| did(&|| assert!(run_account(&h, &p, "a1", zone, day.parse().unwrap(), 9000).error.is_none())).2;
        assert!(again("Europe/Rome", "2026-12-26") > 0);
        assert_eq!(again("Europe/Rome", "2026-12-26"), 0);
        assert!(again("Europe/Rome", "2026-12-27") > 0);
        assert_eq!(again("Europe/Rome", "2026-12-27"), 0);
    }

    #[test]
    fn removed_while_a_calendar_is_read() {
        /// the Calendar goes with the first REPORT
        struct Goes<'a>(&'a dyn Http, &'a Phone);
        impl Http for Goes<'_> {
            fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> Result<Resp, String> {
                let r = self.0.send(method, url, headers, body);
                self.1.gone.set(self.1.gone.get() || method == "REPORT");
                r
            }
        }
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        let (before, token) = (h.kinds().len(), p.cal().sync_token);
        let o = run_account(&Goes(&h, &p), &p, "a1", ZONE, today(), 9000);
        assert_eq!(h.kinds()[before..], ["list", "delta"], "not what is new");
        assert_eq!((o.error, o.next, p.account().error, p.cal().sync_token), (None, Pause::None, String::new(), token));
        // there again
        p.gone.set(false);
        p.sync(&h);
        assert_eq!(p.event("B").title, "B");
    }

    #[test]
    fn a_panic_stops_one_account_only() {
        struct Bad;
        impl Http for Bad {
            fn send(&self, _: &str, _: &str, _: &[(&str, &str)], _: &str) -> Result<Resp, String> {
                panic!("nobody thought of this")
            }
        }
        let (p, h) = two_accounts();
        p.rename("A", "A2");
        let o = run_guarded(&Bad, &p, "a1", ZONE, today(), 9000);
        assert_eq!((o.error.as_deref(), o.next), (Some("Something in this account could not be read"), Pause::Failed));
        assert_eq!(p.account().error, "Something in this account could not be read");
        assert_eq!(p.queue().len(), 1, "the change still waits");
        assert_eq!(run_guarded(&h, &p, "a2", ZONE, today(), 9000).error, None);
        assert_eq!(run_guarded(&h, &p, "a1", ZONE, today(), 9000).error, None);
        settled(&p, &h, &["A2"]);
    }

    #[test]
    fn what_the_next_sync_waits_for() {
        for (fault, next) in [(Fault::Status(401), Pause::Password), (Fault::Status(503), Pause::Failed), (Fault::Status(429), Pause::Failed), (Fault::Status(500), Pause::Failed), (Fault::Down, Pause::Failed), (Fault::Lost, Pause::Failed), (Fault::None, Pause::None)] {
            let (p, h) = synced();
            h.fail("list", fault);
            assert_eq!(p.sync(&h).next, next);
        }
        // the queue and the calendars say it too
        let (p, h) = synced();
        h.fail("delta", Fault::Status(401));
        assert_eq!(p.sync(&h).next, Pause::Password);
        p.rename("A", "A2");
        h.fail("put", Fault::Status(401));
        assert_eq!(p.sync(&h).next, Pause::Password);
        assert_eq!(p.sync(&h).next, Pause::None);
        // a calendar that is missing, a new event the server does not take yet
        let (p, h) = three_waiting();
        h.lists.borrow_mut().push_back(vec!["home"]);
        assert_eq!(p.sync(&h).next, Pause::Short);
        let (p, h) = synced();
        p.add("New");
        h.fail("put", Fault::Status(412));
        h.fail("put", Fault::Status(412));
        assert_eq!(p.sync(&h).next, Pause::Short);
        // the screen went off
        p.left.set(2);
        assert_eq!(p.sync(&h).next, Pause::None);
    }

    #[test]
    fn a_second_look_comes_later() {
        let (p, h) = three_waiting();
        *h.cals.borrow_mut() = vec!["home"];
        let at = |t: i64| run_account(&h, &p, "a1", ZONE, today(), t).toasts.len();
        assert_eq!(at(10_000), 0);
        assert_eq!(at(10_060), 0, "one fault of the server can last a minute");
        assert_eq!(at(10_299), 0);
        // the clock was set back: from there again
        assert_eq!(at(500), 0);
        assert_eq!(at(700), 0);
        assert_eq!(p.queue().len(), 3);
        assert_eq!(at(800), 3);
    }

    #[test]
    fn an_event_with_no_length_moves_as_it_is() {
        let (p, h) = two_calendars();
        h.set("z", &text("z", "Z", OLD).replace("DTEND:20261228T100000", "DTEND:20261228T090000"));
        p.sync(&h);
        assert_eq!(p.event("Z").end, "");
        move_to(&p, "Z", HOME_CAL);
        assert_eq!(p.event("Z").end, "", "the copy has none either");
        p.sync(&h);
        assert_eq!(p.event("Z").end, "");
    }

    // ---- calendars missing from a list ----

    /// The shell starts again: the store as it is on the card
    fn restart(p: &Phone) {
        let text = serde_json::to_string(&p.store.borrow().data).unwrap();
        *p.store.borrow_mut() = Store::memory(serde_json::from_str(&text).unwrap());
    }

    /// "A" and "B" in work, with an edit, a delete and a new event waiting
    fn three_waiting<'a>() -> (Phone, Server<'a>) {
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        p.sync(&h);
        p.rename("A", "A2");
        p.delete("B");
        p.add("New");
        (p, h)
    }
    fn sent(h: &Server) -> usize {
        h.count("put") + h.count("delete")
    }

    #[test]
    fn a_delete_not_found_and_then_no_look() {
        for moved in [false, true] {
            for f in [Fault::Lost, Fault::Down, Fault::Status(500), Fault::Status(403), Fault::TooBig] {
                let (p, h) = if moved { two_calendars() } else { synced() };
                if moved {
                    move_to(&p, "A", HOME_CAL);
                } else {
                    p.delete("A");
                }
                h.fail("delete", Fault::Status(404));
                h.fail("get", f);
                let o = p.sync(&h);
                assert!(o.error.is_some() && o.toasts.is_empty(), "{:?}", o.toasts);
                assert_eq!(p.queue().iter().map(|q| q.op.as_str()).collect::<Vec<_>>(), [DELETE], "it is still to be done");
                h.faults.borrow_mut().clear();
                assert!(p.sync(&h).error.is_none());
                settled(&p, &h, if moved { &["A"] } else { &[] });
            }
        }
    }

    #[test]
    fn no_calendar_at_all_in_the_list() {
        let (p, h) = three_waiting();
        for _ in 0..3 {
            h.lists.borrow_mut().push_back(vec![]);
            let o = p.sync(&h);
            assert_eq!((o.error.as_deref(), o.toasts.len()), (Some("The server lists no calendars for this account"), 0));
            assert_eq!(p.account().error, "The server lists no calendars for this account");
            assert_eq!((sent(&h), p.queue().len(), p.titles()), (0, 3, vec!["A2".to_string(), "New".to_string()]));
            restart(&p);
        }
        let o = p.sync(&h);
        assert_eq!((o.error, o.toasts.len()), (None, 0));
        settled(&p, &h, &["A2", "New"]);
    }

    #[test]
    fn missing_from_one_list() {
        let (p, h) = three_waiting();
        for _ in 0..2 {
            h.lists.borrow_mut().push_back(vec!["home"]);
            let o = p.sync(&h);
            assert_eq!((o.error, o.toasts.len()), (None, 0));
            assert_eq!((sent(&h), p.queue().len(), p.titles()), (0, 3, vec!["A2".to_string(), "New".to_string()]));
            restart(&p);
            // a list that fails, or has nothing in it, says neither
            h.fail("list", Fault::Status(500));
            assert!(p.sync(&h).toasts.is_empty());
            h.lists.borrow_mut().push_back(vec![]);
            assert!(p.sync(&h).toasts.is_empty());
            assert_eq!((sent(&h), p.queue().len()), (0, 3));
            // it is back, but the server is busy: the next one missing is
            // a first one again
            h.fail("put", Fault::Status(503));
            assert!(p.sync(&h).toasts.is_empty());
            assert_eq!(p.queue().len(), 3);
        }
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["A2", "New"]);
    }

    #[test]
    fn missing_from_two_lists() {
        let (p, h) = three_waiting();
        *h.cals.borrow_mut() = vec!["home"];
        assert!(p.sync(&h).toasts.is_empty());
        restart(&p);
        // changed again meanwhile: the last one counts
        p.rename("A2", "A3");
        assert_eq!(p.sync(&h).toasts.len(), 3);
        assert_eq!((p.titles(), p.queue().len(), sent(&h)), (vec!["A3".to_string(), "New".to_string()], 0, 0));
        assert!(["A3", "New"].iter().all(|t| p.event(t).cal.is_empty()));
        assert!(!p.files.borrow().contains_key(CAL));
        assert_eq!(p.store.borrow().data.account_cals.iter().map(|c| c.name.clone()).collect::<Vec<_>>(), ["home"]);
    }

    #[test]
    fn two_lists_in_one_sync_count_once() {
        // it goes just after the first list of the sync
        let (p, h) = synced();
        p.rename("A", "A2");
        *h.cals.borrow_mut() = vec!["home"];
        h.lists.borrow_mut().push_back(vec!["work", "home"]);
        h.fail("put", Fault::Status(409));
        h.fail("get", Fault::Status(404));
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!((h.count("list"), p.queue().len()), (2, 1));
        assert_eq!(p.sync(&h).toasts, ["The calendar of “A2” is no longer on the server. The event is kept on this phone."]);
        // missing already, and another one is found gone while sending
        let (p, h) = two_calendars();
        assert!(add_event(&mut p.store.borrow_mut(), HOME_CAL, "2026-12-29", "09:00", "Other", 30, ZONE, LATER));
        p.rename("A", "A2");
        h.lists.borrow_mut().extend([vec!["home"], vec!["third"]]);
        h.fail("put", Fault::Status(409));
        h.fail("get", Fault::Status(404));
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!((h.count("list"), p.queue().len()), (2, 2));
        p.sync(&h);
        assert_eq!(p.titles(), ["A2", "Other"]);
        assert!(p.queue().is_empty() && p.event("A2").cal == CAL && p.event("Other").cal == HOME_CAL);
    }

    #[test]
    fn moved_out_of_a_missing_calendar() {
        const TOLD: &str = "“A” could not be removed from work: that calendar is no longer on the server.";
        // the copy got there, or it still waits: the old one stays behind
        for waits in [false, true] {
            let (p, h) = two_calendars();
            *h.cals.borrow_mut() = vec!["home"];
            move_to(&p, "A", HOME_CAL);
            if waits {
                h.fail("put", Fault::Status(500));
            }
            assert!(p.sync(&h).toasts.is_empty());
            assert_eq!(h.count("delete"), 0);
            assert_eq!(p.sync(&h).toasts, [TOLD]);
            assert_eq!((p.titles(), p.queue().len(), p.event("A").cal.as_str()), (vec!["A".to_string()], 0, HOME_CAL));
            assert_eq!(there(&h), ["/cal/home", "/cal/work"]);
        }
        // moved while it was held already, and then it is back
        let (p, h) = two_calendars();
        p.rename("A", "A2");
        h.lists.borrow_mut().push_back(vec!["home"]);
        p.sync(&h);
        move_to(&p, "A2", HOME_CAL);
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["A2"]);
        assert_eq!(there(&h), ["/cal/home"]);
    }

    #[test]
    fn erased_or_removed_while_a_calendar_is_missing() {
        let (p, h) = three_waiting();
        h.lists.borrow_mut().push_back(vec!["home"]);
        p.sync(&h);
        p.store.borrow_mut().data.wipe_calendar(false);
        p.add("Later");
        h.lists.borrow_mut().push_back(vec!["home"]);
        assert!(p.sync(&h).toasts.is_empty(), "the first time since");
        assert_eq!((p.titles(), p.queue().len()), (vec!["Later".to_string()], 1));
        let _ = p.store.borrow_mut().remove_account("a1");
        assert!(p.titles().is_empty() && p.queue().is_empty() && p.store.borrow().data.account_cals.is_empty());
    }

    #[test]
    fn nothing_is_sent_without_a_list() {
        let (p, h) = three_waiting();
        h.fail("list", Fault::Status(500));
        let o = p.sync(&h);
        assert_eq!((o.error.as_deref(), o.toasts.len()), (Some("The server did not answer"), 0));
        assert_eq!((sent(&h), p.queue().len()), (0, 3));
        assert_eq!(p.sync(&h).error, None);
        settled(&p, &h, &["A2", "New"]);
    }

    #[test]
    fn a_409_and_then_no_look() {
        for f in [Fault::Lost, Fault::Status(500), Fault::Status(403)] {
            let (p, h) = synced();
            p.rename("A", "A2");
            h.fail("put", Fault::Status(409));
            h.fail("get", f);
            let o = p.sync(&h);
            assert!(o.error.is_some() && o.toasts.is_empty(), "{:?}", o.toasts);
            assert_eq!((p.queue().len(), p.titles()), (1, vec!["A2".to_string()]));
            assert_eq!(p.sync(&h).error, None);
            settled(&p, &h, &["A2"]);
        }
    }

    #[test]
    fn a_calendar_in_the_servers_trash() {
        // Nextcloud still takes changes for it: they would be gone with it
        let (p, h) = synced();
        h.set("b", &text("b", "B", OLD));
        p.sync(&h);
        p.rename("A", "A2");
        p.delete("B");
        p.add("New");
        *h.cals.borrow_mut() = vec!["home"];
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!((sent(&h), h.count("list")), (0, 1));
        let o = p.sync(&h);
        assert_eq!(o.toasts, ["The calendar of “A2” is no longer on the server. The event is kept on this phone.", "“B” could not be removed from work: that calendar is no longer on the server.", "“New” could not be saved to work. It is kept on this phone."]);
        assert_eq!((p.titles(), p.queue().len(), o.error), (vec!["A2".to_string(), "New".to_string()], 0, None));
        assert_eq!(h.count("put") + h.count("delete"), 0);
        assert_eq!(h.count("list"), 1);
    }

    #[test]
    fn no_calendar_can_be_a_409() {
        // Radicale, when the list of calendars did not say it before
        let (p, h) = synced();
        p.rename("A", "A2");
        *h.cals.borrow_mut() = vec!["home"];
        h.lists.borrow_mut().push_back(vec!["work", "home"]);
        h.fail("put", Fault::Status(409));
        h.fail("get", Fault::Status(404));
        assert!(p.sync(&h).toasts.is_empty());
        assert_eq!(p.sync(&h).toasts, ["The calendar of “A2” is no longer on the server. The event is kept on this phone."]);
        assert_eq!((p.titles(), p.queue().len()), (vec!["A2".to_string()], 0));
        // the calendar is there: the server does not want the change
        let (p, h) = synced();
        p.rename("A", "A2");
        h.fail("put", Fault::Status(409));
        assert_eq!(p.sync(&h).toasts, ["“A2” could not be changed on the server."]);
        settled(&p, &h, &["A"]);
    }

    #[test]
    fn a_delete_that_is_not_allowed_can_be_a_404() {
        // Nextcloud, a shared calendar that became read only
        let (p, h) = synced();
        p.delete("A");
        h.fail("delete", Fault::Status(404));
        let o = p.sync(&h);
        assert_eq!((o.toasts, o.error), (vec!["“A” could not be changed on the server.".to_string()], None));
        settled(&p, &h, &["A"]);
    }

    #[test]
    fn deleted_on_a_server_that_does_not_say_so() {
        // our own delete, whose answer was lost
        let (p, h) = synced();
        h.mute.set(true);
        p.delete("A");
        h.fail("delete", Fault::Lost);
        p.sync(&h);
        let o = p.sync(&h);
        assert_eq!((o.toasts.len(), o.error), (0, None));
        settled(&p, &h, &[]);
        // somebody else's, while the phone had an edit
        let (p, h) = synced();
        h.mute.set(true);
        p.rename("A", "A2");
        h.drop_item("a");
        let o = p.sync(&h);
        assert_eq!((o.toasts, o.error), (vec!["“A2” was deleted on the server.".to_string()], None));
        settled(&p, &h, &[]);
    }

    #[test]
    fn a_new_event_with_no_place_is_told_once() {
        let (p, h) = synced();
        p.add("New");
        let mut told = Vec::new();
        for _ in 0..3 {
            h.fail("put", Fault::Status(412));
            h.fail("put", Fault::Status(412));
            told.extend(p.sync(&h).toasts);
        }
        assert_eq!(told, ["The server does not take “New” yet. It is kept on this phone and tried again."]);
        assert_eq!((p.titles(), p.queue().len()), (vec!["A".to_string(), "New".to_string()], 1));
        p.sync(&h);
        settled(&p, &h, &["A", "New"]);
    }

    #[test]
    fn a_new_event_refused_but_edited_meanwhile() {
        let (p, h) = synced();
        let p = std::rc::Rc::new(p);
        p.add("New");
        h.fail("put", Fault::Status(403));
        let q = p.clone();
        *h.during.borrow_mut() = Some(("put", Box::new(move || q.rename("New", "Newer"))));
        assert!(p.sync(&h).toasts.is_empty());
        settled(&p, &h, &["A", "Newer"]);
    }

    #[test]
    fn words_and_addresses() {
        assert_eq!(error_text(&DavError::Net("Dns Failed".into())), "No network");
        assert_eq!(error_text(&DavError::Net("unreadable answer: x".into())), "The server did not answer");
        #[cfg(feature = "native")]
        for k in [ureq::ErrorKind::Dns, ureq::ErrorKind::ConnectionFailed] {
            assert!(no_network(&k.to_string()));
        }
        assert_eq!(server_url(" cloud.example.org "), "https://cloud.example.org/");
        assert_eq!(server_url("https://ada:secret@cloud.example.org/dav"), "https://cloud.example.org/dav");
        assert_eq!(server_url("http://cloud.example.org"), "http://cloud.example.org/");
    }

    // ---- a real server ----

    /// A server, and the answer to one kind of request that never comes
    #[cfg(feature = "native")]
    struct Cut<'a>(&'a crate::dav::Basic, Cell<&'static str>);
    #[cfg(feature = "native")]
    impl Http for Cut<'_> {
        fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &str) -> Result<Resp, String> {
            let r = self.0.send(method, url, headers, body);
            if self.1.get() == method {
                self.1.set("");
                return Err("Network Error".into());
            }
            r
        }
        fn auth(&self) -> Option<String> {
            self.0.auth()
        }
        fn site(&self) -> Option<String> {
            self.0.site()
        }
    }

    /// Both ways against a real server, in a calendar of its own that is
    /// deleted at the end (on Nextcloud it goes to the trash, and stays
    /// there until that is emptied). For a test account that has a calendar already:
    /// `CHEIP_DAV_URL=... CHEIP_DAV_USER=... CHEIP_DAV_PASS=... cargo test
    /// --no-default-features --features screens --lib live_round_trip --
    /// --ignored`. Without the three it does nothing. With `TZ=Europe/Rome`
    /// the times have a zone, as on a phone
    #[cfg(feature = "native")]
    #[test]
    #[ignore = "needs a CalDAV server"]
    fn live_round_trip() {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let (Some(url), Some(user), Some(pass)) = (var("CHEIP_DAV_URL"), var("CHEIP_DAV_USER"), var("CHEIP_DAV_PASS")) else {
            println!("skipped: CHEIP_DAV_URL, CHEIP_DAV_USER and CHEIP_DAV_PASS are not set");
            return;
        };
        let site = server_url(&url);
        let bad = crate::dav::Basic::new(user.clone(), format!("{pass}x"), site.clone());
        let http = crate::dav::Basic::new(user, pass, site.clone());
        // the other device
        let dev = |method: &str, at: &str, body: &str| {
            let auth = http.header();
            let kind = if method == "PUT" { "text/calendar; charset=utf-8" } else { "application/xml; charset=utf-8" };
            http.send(method, at, &[("Authorization", &auth), ("Content-Type", kind)], body).unwrap()
        };
        let found = caldav::discover(&http, &site).unwrap();
        assert_eq!(caldav::discover(&bad, &site).unwrap_err(), DavError::Auth);
        let cal = format!("{}/cheip-test-{}/", found.home.trim_end_matches('/'), ics::new_uid().split('@').next().unwrap());
        assert_eq!(dev("MKCALENDAR", &cal, "").status, 201);
        // whatever happens, it does not stay
        struct Clean<F: Fn()>(F);
        impl<F: Fn()> Drop for Clean<F> {
            fn drop(&mut self) {
                (self.0)();
            }
        }
        let _clean = Clean(|| {
            dev("DELETE", &cal, "");
        });

        let zone = var("TZ").filter(|z| z.parse::<chrono_tz::Tz>().is_ok()).unwrap_or_else(|| ZONE.into());
        let p = Phone::new();
        *p.zone.borrow_mut() = zone.clone();
        {
            let mut s = p.store.borrow_mut();
            s.data.accounts[0].home = found.home.clone();
            let _ = s.set_account_cals("a1", &caldav::list(&http, &found.home).unwrap());
            for c in s.data.account_cals.iter_mut() {
                c.shown = c.href == cal;
            }
        }
        let id = p.store.borrow().data.account_cals.iter().find(|c| c.shown).expect("the new calendar is listed").id.clone();
        let cut = Cut(&http, Cell::new(""));
        let sync = || {
            p.now.set(p.now.get() + 1000);
            let o = run_account(&cut, &p, "a1", &zone, today(), p.now.get());
            (o.toasts, o.error)
        };
        let fine = (Vec::new(), None);
        let there = |href: &str| Some(dev("GET", href, "")).filter(|r| r.status == 200).map(|r| r.body);
        let settled = |titles: &[&str]| assert_eq!((p.titles(), p.queue().len()), (titles.iter().map(|t| t.to_string()).collect(), 0));
        assert_eq!(sync(), fine);

        // a new event, its answer lost, changed again before the next sync
        assert!(add_event(&mut p.store.borrow_mut(), &id, "2026-12-29", "09:00", "New", 30, &zone, LATER));
        cut.1.set("PUT");
        assert!(sync().1.is_some());
        p.rename("New", "New 2");
        assert_eq!(sync(), fine);
        settled(&["New 2"]);
        let mine = p.event("New 2").href;
        let zones = usize::from(!zone.is_empty());
        let is = |time: &str| {
            let raw = there(&mine).unwrap();
            assert!(raw.contains("SUMMARY:New 2"));
            assert_eq!(raw.matches("BEGIN:VTIMEZONE").count(), zones, "{raw}");
            assert_eq!(single(&raw, &p.event("New 2").uid).unwrap().time, time, "{raw}");
        };
        is("09:00");
        assert_eq!(p.change("New 2", save("14:30", "New 2", None, &id)), Applied::Done);
        assert_eq!(sync(), fine);
        settled(&["New 2"]);
        is("14:30");

        // theirs: comes, is changed here, and keeps its own lines
        let a = format!("{cal}a.ics");
        assert!(dev("PUT", &a, &text("a", "A", OLD)).status < 300);
        assert_eq!(sync(), fine);
        p.rename("A", "A2");
        assert_eq!(sync(), fine);
        let raw = there(&a).unwrap();
        assert!(raw.contains("SUMMARY:A2") && raw.contains("X-NOTE:keep me"), "{raw}");

        // changed on both sides: theirs stays
        p.rename("A2", "Mine");
        assert!(dev("PUT", &a, &text("a", "Theirs", LATER)).status < 300);
        assert_eq!(sync(), (vec!["“Mine” was changed on the server. The server copy is kept.".to_string()], None));
        settled(&["New 2", "Theirs"]);

        // deleted there while it was changed here, and deleted here with the answer lost
        p.rename("Theirs", "Mine");
        assert!(dev("DELETE", &a, "").status < 300);
        p.delete("New 2");
        cut.1.set("DELETE");
        let first = sync();
        assert_eq!(first.0, ["“Mine” was deleted on the server."]);
        assert_eq!(sync(), fine);
        settled(&[]);
        assert_eq!((there(&a), there(&mine)), (None, None));

        // all gone, and the server does not know our token
        assert!(dev("PUT", &a, &text("a", "A", OLD)).status < 300);
        assert_eq!(sync(), fine);
        settled(&["A"]);
        assert!(dev("DELETE", &a, "").status < 300);
        p.store.borrow_mut().data.account_cals.iter_mut().find(|c| c.id == id).unwrap().sync_token = "data:,unknown".into();
        assert_eq!(sync(), fine);
        settled(&[]);
        assert!(!p.store.borrow().data.account_cals.iter().find(|c| c.id == id).unwrap().sync_token.starts_with("data:"));

        // the calendar goes while an event of it waits
        assert!(add_event(&mut p.store.borrow_mut(), &id, "2026-12-29", "09:00", "Kept", 30, &zone, LATER));
        assert!(dev("DELETE", &cal, "").status < 300);
        assert_eq!(sync(), fine);
        assert_eq!(p.queue().len(), 1, "one list can be wrong");
        let (toasts, error) = sync();
        assert!(toasts.len() == 1 && toasts[0].starts_with("“Kept” could not be saved to ") && error.is_none(), "{toasts:?} {error:?}");
        settled(&["Kept"]);
        assert_eq!(p.event("Kept").cal, "");
    }
}
