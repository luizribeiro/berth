//! How long a VM lives. A spec says it in up to six words, of which requests and stored specs from
//! before the three timers use only `ttlSeconds` and `onExpire`. Everybody else asks for its
//! [`Lifetime`].

use roost_types::{FieldOrigin, Millis, OnExpire, Origins};

use crate::{FieldError, SpecChange, VmSpec, built_in, code, path};

/// Whoever wants a VM for longer wants a persistent one. Holds for each of the three timers.
pub const MAX_EPHEMERAL_SECONDS: u64 = 90 * 24 * 60 * 60;

/// Whoever moves a hard end counts from his own clock, and thinks about it before he sends it.
const LATE_SECONDS: u64 = 5 * 60;

/// What becomes of a VM by itself. All times are in seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifetime {
    /// It is there until somebody deletes it.
    Persistent {
        /// Stopped this long after its creation. It keeps its disks.
        stop_after: Option<u64>,
    },
    /// Without a hard end it has both of the other timers, so there is no VM that stays without
    /// being persistent.
    Ephemeral {
        /// Stopped after nobody has used it for so long.
        idle: Option<u64>,
        /// Deleted after it has been stopped for so long.
        keep_stopped: Option<u64>,
        /// The hard end: deleted this long after its creation, used or not.
        delete_after: Option<u64>,
    },
}

impl Lifetime {
    pub fn is_ephemeral(self) -> bool {
        matches!(self, Self::Ephemeral { .. })
    }

    /// Stopped after nobody has used it for so long.
    pub fn idle(self) -> Option<u64> {
        match self {
            Self::Persistent { .. } => None,
            Self::Ephemeral { idle, .. } => idle,
        }
    }

    /// Deleted after it has been stopped for so long.
    pub fn keep_stopped(self) -> Option<u64> {
        match self {
            Self::Persistent { .. } => None,
            Self::Ephemeral { keep_stopped, .. } => keep_stopped,
        }
    }

    /// The hard end.
    pub fn delete_after(self) -> Option<u64> {
        match self {
            Self::Persistent { .. } => None,
            Self::Ephemeral { delete_after, .. } => delete_after,
        }
    }

    /// The end whose time is known from the creation of the VM on, and what happens then.
    pub fn end(self) -> Option<(u64, OnExpire)> {
        match self {
            Self::Persistent { stop_after } => Some((stop_after?, OnExpire::Stop)),
            Self::Ephemeral { delete_after, .. } => Some((delete_after?, OnExpire::Delete)),
        }
    }

    /// Whether a spec says there how long its VM lives.
    pub fn has(path: &str) -> bool {
        path == path::TTL_SECONDS || WITH_DEFAULT.contains(&path)
    }

    /// Where a spec says when [`Self::end`] is.
    pub fn path_of_end(self) -> &'static str {
        match self {
            Self::Persistent { .. } => path::TTL_SECONDS,
            Self::Ephemeral { .. } => path::DELETE_AFTER,
        }
    }
}

/// What a spec says about the lifetime of its VM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Words {
    pub persistent: Option<bool>,
    pub idle: Option<u64>,
    pub keep_stopped: Option<u64>,
    pub delete_after: Option<u64>,
    pub ttl: Option<u64>,
    pub on_expire: Option<OnExpire>,
}

/// Those that can come from a default.
pub(crate) const WITH_DEFAULT: [&str; 4] = [
    path::PERSISTENT,
    path::IDLE_TIMEOUT,
    path::KEEP_STOPPED,
    path::DELETE_AFTER,
];

impl Words {
    pub fn of(spec: &VmSpec) -> Self {
        Self {
            persistent: spec.persistent,
            idle: spec.idle_timeout_seconds,
            keep_stopped: spec.keep_stopped_seconds,
            delete_after: spec.delete_after_seconds,
            ttl: spec.ttl_seconds,
            on_expire: spec.on_expire,
        }
    }

    pub fn write_to(self, spec: &mut VmSpec) {
        spec.persistent = self.persistent;
        spec.idle_timeout_seconds = self.idle;
        spec.keep_stopped_seconds = self.keep_stopped;
        spec.delete_after_seconds = self.delete_after;
        spec.ttl_seconds = self.ttl;
        spec.on_expire = self.on_expire;
    }

    pub fn timers(self) -> [(&'static str, Option<u64>); 3] {
        [
            (path::IDLE_TIMEOUT, self.idle),
            (path::KEEP_STOPPED, self.keep_stopped),
            (path::DELETE_AFTER, self.delete_after),
        ]
    }

    pub fn has_timer(self) -> bool {
        self.timers().iter().any(|(_, seconds)| seconds.is_some())
    }

    /// `None` if a default has to say it.
    pub fn is_ephemeral(self) -> Option<bool> {
        let is_deleted = self.on_expire == Some(OnExpire::Delete);
        match self.persistent {
            Some(persistent) => Some(!persistent),
            None if self.has_timer() || is_deleted => Some(true),
            None => (self.ttl.is_some() || self.on_expire.is_some()).then_some(false),
        }
    }

    /// The same in the words that the API shows: `onExpire` only repeats what `ttlSeconds` means.
    /// `onExpire: delete` stays where nothing says when that is.
    pub fn translated(mut self) -> Self {
        let Some(is_ephemeral) = self.is_ephemeral() else {
            return self;
        };
        self.persistent = Some(!is_ephemeral);
        if !is_ephemeral {
            self.on_expire = self.ttl.map(|_| OnExpire::Stop);
            return self;
        }
        if self.on_expire == Some(OnExpire::Delete) {
            self.delete_after = self.delete_after.or(self.ttl.take());
        }
        if self.delete_after.is_some() {
            self.on_expire = None;
        }
        self
    }

    /// The first word that a complete spec has and this one lacks.
    pub fn missing(self) -> Option<&'static str> {
        let words = self.translated();
        if words.persistent != Some(false) {
            return words.persistent.is_none().then_some(path::PERSISTENT);
        }
        if words.delete_after.is_some() {
            return None;
        }
        if words.on_expire.is_some() {
            return Some(path::DELETE_AFTER);
        }
        let is_idle_missing = words.idle.is_none().then_some(path::IDLE_TIMEOUT);
        is_idle_missing.or_else(|| words.keep_stopped.is_none().then_some(path::KEEP_STOPPED))
    }

    pub fn lifetime(self) -> Lifetime {
        let words = self.translated();
        if words.is_ephemeral() == Some(true) {
            Lifetime::Ephemeral {
                idle: words.idle,
                keep_stopped: words.keep_stopped,
                delete_after: words.delete_after,
            }
        } else {
            Lifetime::Persistent {
                stop_after: words.ttl,
            }
        }
    }

    /// What a VM with these words has to be after the change. `asked` has the words of the whole new
    /// spec, which for a patch is the stored one with the patch in it.
    ///
    /// The result can contradict itself where the change does. It goes through
    /// [`crate::validate`] before [`Self::settled`].
    pub fn after(self, change: SpecChange<'_>, asked: Self) -> Self {
        match change {
            SpecChange::Put(_) | SpecChange::Declared(_) if asked == Self::default() => self,
            SpecChange::Put(_) | SpecChange::Declared(_) => asked,
            SpecChange::Patch(_) => self.patched(change, asked),
        }
    }

    /// Most words of the VM contradict what a patch makes of it, if that is something else than
    /// before. So a patch only has to say what the VM shall be.
    fn patched(self, change: SpecChange<'_>, mut merged: Self) -> Self {
        let names = |path| change.names(path);
        if !names(path::ON_EXPIRE) {
            // It only repeated what the time of the VM meant, which may be gone by now.
            merged.on_expire = None;
        }
        let said = merged.only(names);
        let is_deleted = said.on_expire == Some(OnExpire::Delete);
        let goes = said.persistent == Some(false) || said.has_timer() || is_deleted;
        // To take back `onExpire: delete` is how a VM was kept before there was another word for it.
        let is_spared = names(path::ON_EXPIRE)
            && said.on_expire.is_none()
            && !WITH_DEFAULT.into_iter().any(names);
        let stays = said.persistent == Some(true)
            || said.on_expire == Some(OnExpire::Stop)
            || (said.ttl.is_some() && !is_deleted)
            || is_spared;
        let names_end = names(path::TTL_SECONDS) || names(path::DELETE_AFTER);
        let was_ephemeral = self.is_ephemeral() == Some(true);
        match (stays, goes) {
            (true, true) => said,
            (true, false) if was_ephemeral => Self {
                persistent: Some(true),
                ..said
            },
            (false, true) if !was_ephemeral => Self {
                // The time of its end is still what somebody chose for this VM.
                ttl: if is_deleted && !names_end {
                    self.ttl
                } else {
                    said.ttl
                },
                ..said
            },
            (false, true) if is_deleted && !names(path::DELETE_AFTER) => {
                if names(path::TTL_SECONDS) {
                    Self {
                        delete_after: None,
                        ..merged
                    }
                } else {
                    // Repeats what the VM is if it has a hard end.
                    merged.translated()
                }
            }
            _ => merged,
        }
    }

    fn only(self, names: impl Fn(&'static str) -> bool) -> Self {
        fn kept<T>(is_named: bool, value: Option<T>) -> Option<T> {
            value.filter(|_| is_named)
        }
        Self {
            persistent: kept(names(path::PERSISTENT), self.persistent),
            idle: kept(names(path::IDLE_TIMEOUT), self.idle),
            keep_stopped: kept(names(path::KEEP_STOPPED), self.keep_stopped),
            delete_after: kept(names(path::DELETE_AFTER), self.delete_after),
            ttl: kept(names(path::TTL_SECONDS), self.ttl),
            on_expire: kept(names(path::ON_EXPIRE), self.on_expire),
        }
    }

    /// The words that a VM has after the change, with the origins of those that nobody chose: what
    /// `stored` has from a default stays unless the change says another value. What is still missing
    /// then, today's defaults say. `self` is from [`Self::after`].
    pub fn settled(
        self,
        stored: Self,
        origins: &Origins,
        change: SpecChange<'_>,
    ) -> (Self, Origins) {
        let said = self.translated();
        let mut words = said;
        let from_default = |path: &str| origins.contains_key(path);
        let both_ephemeral =
            (stored.is_ephemeral(), said.is_ephemeral()) == (Some(true), Some(true));
        if both_ephemeral && !matches!(change, SpecChange::Patch(_)) {
            if words.delete_after.is_none() && from_default(path::DELETE_AFTER) {
                words.delete_after = stored.delete_after;
                words = words.translated();
            }
            // A new hard end stands alone.
            let has_end = words.delete_after.is_some() || words.on_expire.is_some();
            if !has_end || stored.delete_after.is_some() {
                let put_back = |path, had: Option<u64>| had.filter(|_| from_default(path));
                words.idle = (words.idle).or_else(|| put_back(path::IDLE_TIMEOUT, stored.idle));
                words.keep_stopped = (words.keep_stopped)
                    .or_else(|| put_back(path::KEEP_STOPPED, stored.keep_stopped));
            }
        }
        let is_chosen = |path: &str| match change {
            // Whoever reads a VM and writes it back does not choose what was in it.
            SpecChange::Put(_) => false,
            // Every VM of a manifest says that it is persistent, whether somebody wrote it there or
            // not.
            SpecChange::Declared(spec) => {
                path != path::PERSISTENT && Self::of(spec).translated().has(path)
            }
            SpecChange::Patch(patch) => {
                let names = |path| change.names(path);
                match path {
                    // Whoever takes it back chooses nothing, but the timers of the VM can still say it.
                    path::PERSISTENT => [path, path::ON_EXPIRE]
                        .into_iter()
                        .any(|path| patch.get(path).is_some_and(|said| !said.is_null())),
                    path::DELETE_AFTER => {
                        names(path) || (names(path::ON_EXPIRE) && names(path::TTL_SECONDS))
                    }
                    _ => names(path),
                }
            }
        };
        let kept = WITH_DEFAULT.into_iter().filter(|path| {
            words.has(path) && words.value(path) == stored.value(path) && !is_chosen(path)
        });
        let kept = kept.filter_map(|path| Some((path.to_owned(), *origins.get(path)?)));
        (words, kept.collect())
    }

    fn has(self, path: &str) -> bool {
        self.value(path).is_some()
    }

    /// To compare words of any type.
    fn value(self, path: &str) -> Option<u64> {
        match path {
            path::PERSISTENT => self.persistent.map(u64::from),
            path::IDLE_TIMEOUT => self.idle,
            path::KEEP_STOPPED => self.keep_stopped,
            path::DELETE_AFTER => self.delete_after,
            _ => None,
        }
    }
}

/// Says in today's words what a spec meant when somebody stored it, so that no later default can
/// say something else about it. One that says nothing is of a VM that stays, because every VM did
/// that then.
pub fn write_out(spec: &mut VmSpec, origins: &mut Origins) {
    if spec.persistent.is_some() {
        return;
    }
    let mut words = Words::of(spec).translated();
    words.persistent.get_or_insert(true);
    let mut moved: Vec<(&str, FieldOrigin)> = Vec::new();
    let of_end = origins.remove(path::ON_EXPIRE);
    moved.extend(of_end.map(|origin| (path::PERSISTENT, origin)));
    if words.persistent == Some(false) {
        let of_time = origins.remove(path::TTL_SECONDS);
        moved.extend(of_time.map(|origin| (path::DELETE_AFTER, origin)));
        if words.delete_after.is_none() {
            words.delete_after = Some(built_in::DELETE_AFTER_SECONDS);
            words.on_expire = None;
        }
    }
    let moved = moved.into_iter();
    origins.extend(moved.map(|(path, origin)| (path.to_owned(), origin)));
    words.write_to(spec);
}

/// Refuses a hard end that a request moves too far away. One that the VM has already stays. `age` is
/// how long ago the VM was made, because its end counts from then, and `None` for a new one.
pub(crate) fn check_hard_end(
    before: Option<u64>,
    after: Option<u64>,
    age: Option<Millis>,
) -> Result<(), Vec<FieldError>> {
    let passed = age.map_or(0, |age| age.0.div_ceil(1000).saturating_add(LATE_SECONDS));
    let most = passed.saturating_add(MAX_EPHEMERAL_SECONDS);
    if after == before || after.is_none_or(|after| after <= most) {
        return Ok(());
    }
    Err(vec![FieldError {
        path: path::DELETE_AFTER.to_owned(),
        code: code::OUT_OF_RANGE.to_owned(),
        message: format!(
            "must be at most {} days away; a VM that is there for longer is a persistent one",
            MAX_EPHEMERAL_SECONDS / (24 * 60 * 60)
        ),
    }])
}
