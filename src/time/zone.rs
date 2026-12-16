// TZif loading and transition selection adapt the Go standard library's time package.
// Copyright 2009 The Go Authors. All rights reserved.
// See licenses/Go-BSD-3-Clause.txt.

use super::calendar;
use crate::checked::{Access, Checked, convert, violation};
use crate::{
    CallContext, CallOptions, Error, ErrorKind, Limits, Result, Value,
    actor::Actor,
    budget::{Buffer, Charge},
    value::{Bytes, Kind},
};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    mem::size_of,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

mod rules;
mod source;
#[cfg(any(windows, test))]
mod windows;

#[cfg(not(any(
    windows,
    target_os = "android",
    target_os = "ios",
    target_family = "wasm"
)))]
const SOURCES: [&str; 4] = [
    "/usr/share/zoneinfo",
    "/usr/share/lib/zoneinfo",
    "/usr/lib/locale/TZ",
    "/etc/zoneinfo",
];
#[cfg(any(windows, target_os = "ios", target_family = "wasm"))]
const SOURCES: [&str; 0] = [];
#[cfg(target_os = "android")]
const SOURCES: [&str; 2] = [
    "/system/usr/share/zoneinfo/tzdata",
    "/data/misc/zoneinfo/current/tzdata",
];
const MAX_ZONE_BYTES: usize = 10 << 20;
const BUNDLED: &[u8] = include_bytes!("zone/data/zoneinfo.zip");

static ZONEINFO: OnceLock<Option<std::ffi::OsString>> = OnceLock::new();
static BUNDLED_INDEX: OnceLock<Access<source::Index<'static>>> = OnceLock::new();
#[cfg(not(any(
    windows,
    target_os = "android",
    target_os = "ios",
    all(target_family = "wasm", not(target_os = "wasi"))
)))]
static LOCAL_TZ: OnceLock<Option<std::ffi::OsString>> = OnceLock::new();
/// The host's local zone, loaded once per process as Go loads `time.Local`.
/// It is built outside any call's quotas; each resolution charges its own
/// handle on the shared data to the resolving call.
static LOCAL: OnceLock<Arc<Zone>> = OnceLock::new();
/// Zones resolved by name, loaded and kept like [`LOCAL`]. A `None` entry
/// records a name that no source holds.
static NAMED: Actor<Named> = Actor::new(Named::new());
/// Bounds on what [`NAMED`] keeps. Past them a name loads in the resolving
/// call, under its quotas, as every name did before the cache.
const NAMED_ENTRIES: usize = 1024;
const NAMED_BYTES: usize = 4 << 20;
/// The map's own storage for an entry, beyond its name and zone.
const NAMED_ENTRY_BYTES: usize = 64;

/// Searches the zone sources for a name, as [`Zone::search`] does, setting
/// the flag when a source exists but yields no zone.
type Search = fn(&mut CallContext, &[u8], &mut bool) -> Result<Option<Arc<Zone>>>;

struct Named {
    zones: BTreeMap<Box<[u8]>, Option<Arc<Zone>>>,
    bytes: usize,
}

impl Named {
    const fn new() -> Self {
        Self {
            zones: BTreeMap::new(),
            bytes: 0,
        }
    }

    /// The bytes an entry for `name` may still use, or `None` when the cache
    /// is full.
    fn room(&self, name: &[u8]) -> Option<usize> {
        let overhead = name.len().saturating_add(NAMED_ENTRY_BYTES);
        let room = NAMED_BYTES.checked_sub(self.bytes)?.checked_sub(overhead)?;
        (self.zones.len() < NAMED_ENTRIES).then_some(room)
    }

    /// Keeps `zone` under `name` if it fits, and returns the entry for the
    /// name: an earlier one when another call loaded it first.
    fn insert(&mut self, name: &[u8], zone: Option<Arc<Zone>>, size: usize) -> Option<Arc<Zone>> {
        if let Some(kept) = self.zones.get(name) {
            return kept.clone();
        }
        if self.room(name).is_some_and(|room| size <= room) {
            self.bytes += size + name.len() + NAMED_ENTRY_BYTES;
            self.zones.insert(name.into(), zone.clone());
        }
        zone
    }
}

#[derive(Clone, Copy, Debug)]
struct Tzif {
    width: usize,
    times: usize,
    count: usize,
    indices: usize,
    zones: usize,
    zone_count: usize,
    names: usize,
    name_count: usize,
    first: usize,
}

#[derive(Debug)]
pub(super) struct Zone {
    bytes: Value,
    info: Option<Tzif>,
    rules: Option<rules::Rules>,
    offset: i32,
    header: Option<Charge>,
}

#[derive(Clone, Copy)]
pub(super) struct Offset<'a> {
    pub name: &'a [u8],
    pub seconds: i32,
    pub dst: bool,
    pub start: i64,
    pub end: i64,
}

impl<'a> Offset<'a> {
    pub fn utc() -> Self {
        Self {
            name: b"UTC",
            seconds: 0,
            dst: false,
            start: i64::MIN,
            end: i64::MAX,
        }
    }
}

fn invalid() -> Error {
    Error::new(ErrorKind::Argument, "invalid timezone")
}

fn int(bytes: &[u8], index: usize, width: usize) -> Access<i64> {
    let bytes = bytes.tail(index)?;
    if width == 8 {
        Ok(i64::from_be_bytes(
            *bytes
                .first_chunk::<8>()
                .ok_or(violation("eight timezone bytes expected"))?,
        ))
    } else {
        Ok(i64::from(i32::from_be_bytes(
            *bytes
                .first_chunk::<4>()
                .ok_or(violation("four timezone bytes expected"))?,
        )))
    }
}

impl Tzif {
    fn parse(ctx: &mut CallContext, bytes: &[u8]) -> Result<(Self, Option<rules::Rules>)> {
        let Some(header) = bytes.first_chunk::<44>() else {
            return Err(invalid());
        };
        let [b'T', b'Z', b'i', b'f', version @ (0 | b'2' | b'3'), ..] = header else {
            return Err(invalid());
        };
        let counts = |start: usize| -> Result<[usize; 6]> {
            let raw = bytes.get(start..start + 24).ok_or_else(invalid)?;
            let mut counts = [0; 6];
            for (count, &chunk) in counts.iter_mut().zip(raw.as_chunks::<4>().0) {
                *count = u32::from_be_bytes(chunk) as usize;
            }
            Ok(counts)
        };
        let length = |n: [usize; 6], width: usize| -> Result<usize> {
            let total = n[0] as u64
                + n[1] as u64
                + n[2] as u64 * (width as u64 + 4)
                + n[3] as u64 * (width as u64 + 1)
                + n[4] as u64 * 6
                + n[5] as u64;
            usize::try_from(total).map_err(|_| invalid())
        };
        let mut n = counts(20)?;
        let (start, width) = if *version == 0 {
            (44usize, 4)
        } else {
            let header = 44usize.checked_add(length(n, 4)?).ok_or_else(invalid)?;
            n = counts(header.checked_add(20).ok_or_else(invalid)?)?;
            (header.checked_add(44).ok_or_else(invalid)?, 8)
        };
        let end = start.checked_add(length(n, width)?).ok_or_else(invalid)?;
        if end > bytes.len() || n[4] == 0 {
            return Err(invalid());
        }
        let mut info = Self {
            width,
            times: start,
            count: n[3],
            indices: start + n[3] * width,
            zones: start + n[3] * (width + 1),
            zone_count: n[4],
            names: start + n[3] * (width + 1) + n[4] * 6,
            name_count: n[5],
            first: 0,
        };
        let first_transition = if info.count == 0 {
            0
        } else {
            *bytes.get(info.indices).ok_or_else(invalid)? as usize
        };
        let mut first_standard = None;
        let mut before_transition = None;
        for i in 0..info.zone_count {
            ctx.charge(1)?;
            if *bytes.get(info.zones + i * 6 + 5).ok_or_else(invalid)? as usize >= info.name_count {
                return Err(invalid());
            }
            if !info.dst(bytes, i)? {
                first_standard.get_or_insert(i);
                if i < first_transition {
                    before_transition = Some(i);
                }
            }
        }
        let mut zero_used = false;
        for i in 0..info.count {
            ctx.charge(1)?;
            let zone = *bytes.get(info.indices + i).ok_or_else(invalid)? as usize;
            if zone >= info.zone_count {
                return Err(invalid());
            }
            zero_used |= zone == 0;
        }
        if zero_used {
            let before_dst = if info.dst(bytes, first_transition)? {
                before_transition
            } else {
                None
            };
            info.first = before_dst.or(first_standard).unwrap_or(0);
        }
        let extension = if bytes.len() > end + 2
            && bytes.get(end) == Some(&b'\n')
            && bytes.last() == Some(&b'\n')
        {
            rules::Rules::parse(ctx, bytes, end + 1, bytes.len() - 1)?
        } else {
            None
        };
        Ok((info, extension))
    }

    fn dst(self, bytes: &[u8], index: usize) -> Access<bool> {
        Ok(*bytes.at(self.zones + index * 6 + 4)? != 0)
    }
    fn when(self, bytes: &[u8], index: usize) -> Access<i64> {
        int(bytes, self.times + index * self.width, self.width)
    }

    fn offset<'a>(
        self,
        ctx: &mut CallContext,
        bytes: &'a [u8],
        index: usize,
    ) -> Result<Offset<'a>> {
        let record = self.zones + index * 6;
        let start = self.names + *bytes.at(record + 5)? as usize;
        let names = bytes.span(start, self.names + self.name_count)?;
        let mut length = 0;
        for chunk in names.chunks(1024) {
            ctx.charge(1)?;
            ctx.checkpoint()?;
            if let Some(i) = chunk.iter().position(|&b| b == 0) {
                length += i;
                break;
            }
            length += chunk.len();
        }
        Ok(Offset {
            name: names.span(0, length)?,
            seconds: convert::<i32, _>(int(bytes, record, 4)?)?,
            dst: self.dst(bytes, index)?,
            start: i64::MIN,
            end: i64::MAX,
        })
    }
}

impl Zone {
    fn new(
        ctx: &mut CallContext,
        bytes: Value,
        info: Option<Tzif>,
        rules: Option<rules::Rules>,
        offset: i32,
    ) -> Result<Arc<Self>> {
        let header = ctx.reserve(size_of::<Self>() + 2 * size_of::<usize>())?;
        Ok(Arc::new(Self {
            bytes,
            info,
            rules,
            offset,
            header,
        }))
    }

    pub fn fixed(ctx: &mut CallContext, name: &[u8], offset: i32) -> Result<Arc<Self>> {
        let bytes = ctx.bytes(name)?;
        Self::new(ctx, bytes, None, None, offset)
    }

    pub fn import(ctx: &mut CallContext, zone: &Arc<Self>) -> Result<Arc<Self>> {
        if ctx.owns(&zone.header) {
            return Ok(zone.clone());
        }
        let bytes = ctx.import(&zone.bytes)?;
        Self::new(ctx, bytes, zone.info, zone.rules.clone(), zone.offset)
    }

    /// Charges `ctx` for its own handle on a zone built outside any call,
    /// sharing the parsed data. Unlike [`Self::import`], it charges no work,
    /// so a resolution costs the same steps with or without a memory quota.
    fn share(ctx: &mut CallContext, zone: &Arc<Self>) -> Result<Arc<Self>> {
        let Kind::Bytes(data) = &zone.bytes.0 else {
            return Err(crate::checked::internal("zone data is stored as bytes"));
        };
        let bytes = Value(Kind::Bytes(Bytes::import(ctx, data)?));
        Self::new(ctx, bytes, zone.info, zone.rules.clone(), zone.offset)
    }

    fn from_buffer(ctx: &mut CallContext, buffer: Buffer<u8>) -> Result<Option<Arc<Self>>> {
        let (info, rules) = match Tzif::parse(ctx, &buffer.data) {
            Ok(parsed) => parsed,
            Err(error) if error.kind == ErrorKind::Argument => return Ok(None),
            Err(error) => return Err(error),
        };
        let bytes = Value::from_bytes(ctx, buffer)?;
        Self::new(ctx, bytes, Some(info), rules, 0).map(Some)
    }

    /// Loads zone data from `path`. A missing path yields `None`; a path that
    /// exists but yields no zone, because it cannot be opened or read, is not
    /// a regular file, or holds no valid entry, also sets `unreadable`.
    fn read(
        ctx: &mut CallContext,
        path: &Path,
        format: source::Format,
        name: &[u8],
        unreadable: &mut bool,
    ) -> Result<Option<Arc<Self>>> {
        ctx.checkpoint()?;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) => {
                *unreadable |= !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                );
                return Ok(None);
            }
        };
        let zone = match file.metadata() {
            Ok(metadata) if metadata.is_file() => {
                let mut source = source::Source::new(file, metadata.len());
                match source.load(ctx, format, name)? {
                    Some(buffer) => Self::from_buffer(ctx, buffer)?,
                    None => None,
                }
            }
            _ => None,
        };
        *unreadable |= zone.is_none();
        Ok(zone)
    }

    fn file(
        ctx: &mut CallContext,
        path: &Path,
        unreadable: &mut bool,
    ) -> Result<Option<Arc<Self>>> {
        Self::read(ctx, path, source::Format::File, b"", unreadable)
    }

    fn dir_or_zip(
        ctx: &mut CallContext,
        root: &Path,
        name: &[u8],
        unreadable: &mut bool,
    ) -> Result<Option<Arc<Self>>> {
        let bytes = root.as_os_str().as_encoded_bytes();
        if bytes.len() > 4 && bytes.ends_with(b".zip") {
            return Self::read(ctx, root, source::Format::Zip, name, unreadable);
        }
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(name)
        };
        #[cfg(windows)]
        let normalized;
        #[cfg(windows)]
        let _name_charge;
        #[cfg(windows)]
        let name = match std::str::from_utf8(name) {
            Ok(text) => std::ffi::OsStr::new(text),
            Err(_) => {
                use std::os::windows::ffi::OsStringExt;
                let units = windows::filename_units(ctx, name)?;
                // Reserve the geometric growth bound before Rust converts UTF-16 to its OS string.
                let reservation = ctx.reserve(units.data.len().saturating_mul(6).max(8))?;
                normalized = std::ffi::OsString::from_wide(&units.data);
                drop(reservation);
                _name_charge = ctx.reserve(normalized.capacity())?;
                normalized.as_os_str()
            }
        };
        #[cfg(not(any(unix, windows)))]
        let normalized;
        #[cfg(not(any(unix, windows)))]
        let name = {
            let text = match std::str::from_utf8(name) {
                Ok(text) => text,
                Err(_) => {
                    let mut buffer = Buffer::empty();
                    for chunk in name.utf8_chunks() {
                        buffer.extend(ctx, chunk.valid().as_bytes())?;
                        for _ in chunk.invalid() {
                            buffer.extend(ctx, "�".as_bytes())?;
                        }
                    }
                    normalized = buffer;
                    std::str::from_utf8(&normalized.data)
                        .map_err(|_| violation("normalized timezone path must be UTF-8"))?
                }
            };
            std::ffi::OsStr::new(text)
        };
        let capacity = root
            .as_os_str()
            .len()
            .saturating_add(name.len())
            .saturating_add(1);
        let mut reservation = ctx.reserve(capacity)?;
        let mut path = PathBuf::with_capacity(capacity);
        if path.capacity() != capacity {
            reservation = ctx.reserve(path.capacity())?;
        }
        path.push(root);
        if !root.as_os_str().is_empty() {
            path.as_mut_os_string().push("/");
        }
        path.as_mut_os_string().push(name);
        let result = Self::file(ctx, &path, unreadable)?;
        drop(path);
        drop(reservation);
        Ok(result)
    }

    /// Loads a zone from the bundled database. Its directory is indexed once
    /// per process, since it is part of the binary; each lookup still copies
    /// and parses the zone, as Go's `LoadLocation` does.
    fn bundled(ctx: &mut CallContext, name: &[u8]) -> Result<Option<Arc<Self>>> {
        let index = BUNDLED_INDEX
            .get_or_init(|| source::Index::new(BUNDLED))
            .as_ref()
            .map_err(|error| *error)?;
        let Some(payload) = index.get(ctx, name)? else {
            return Ok(None);
        };
        let mut buffer = Buffer::with_capacity(ctx, payload.len())?;
        buffer.extend(ctx, payload)?;
        Self::from_buffer(ctx, buffer)
    }

    fn search(
        ctx: &mut CallContext,
        name: &[u8],
        custom: bool,
        unreadable: &mut bool,
    ) -> Result<Option<Arc<Self>>> {
        if custom {
            let env = ZONEINFO.get_or_init(|| std::env::var_os("ZONEINFO"));
            let _config = ctx.reserve(env.as_ref().map_or(0, |v| v.len()))?;
            if let Some(root) = env.as_deref().filter(|s| !s.is_empty())
                && let Some(zone) = Self::dir_or_zip(ctx, Path::new(root), name, unreadable)?
            {
                return Ok(Some(zone));
            }
        }
        for root in SOURCES {
            #[cfg(target_os = "android")]
            let result = Self::read(
                ctx,
                Path::new(root),
                source::Format::Android,
                name,
                unreadable,
            )?;
            #[cfg(not(target_os = "android"))]
            let result = Self::dir_or_zip(ctx, Path::new(root), name, unreadable)?;
            if result.is_some() {
                return Ok(result);
            }
        }
        #[cfg(target_os = "ios")]
        if let Some(zone) = Self::read(
            ctx,
            Path::new("zoneinfo.zip"),
            source::Format::Zip,
            name,
            unreadable,
        )? {
            return Ok(Some(zone));
        }
        Self::bundled(ctx, name)
    }

    /// Resolves the host's local zone, charging `ctx` for the storage it
    /// retains but not for loading it: the zone is loaded once per process,
    /// outside any call's quotas, so repeated resolutions return identical
    /// data and cost the same in every call.
    ///
    /// Only a loaded zone, or a UTC fallback because nothing exists where the
    /// configuration points, is kept. When a source exists but cannot be read
    /// or parsed, this resolution uses UTC and the next one loads again, so a
    /// transient failure does not fix the process at UTC.
    pub fn local(ctx: &mut CallContext) -> Result<Arc<Self>> {
        ctx.checkpoint()?;
        if let Some(zone) = LOCAL.get() {
            return Self::share(ctx, zone);
        }
        let mut host = CallContext::new(CallOptions {
            limits: Limits {
                steps: None,
                memory_bytes: None,
                ..Limits::default()
            },
            cancellation: ctx.options.cancellation.clone(),
            deadline: ctx.options.deadline,
            ..CallOptions::default()
        });
        let (zone, lasting) = match Self::load_local(&mut host) {
            Ok(loaded) => loaded,
            Err(error) => {
                // An unmetered load stops only for this call's cancellation or
                // deadline, or a failed host allocation; latch it here as well.
                ctx.checkpoint()?;
                return ctx.fail(error.kind, error.message);
            }
        };
        if lasting {
            return Self::share(ctx, LOCAL.get_or_init(|| zone));
        }
        Self::share(ctx, &zone)
    }

    #[cfg(windows)]
    fn load_local(ctx: &mut CallContext) -> Result<(Arc<Self>, bool)> {
        windows::load_local(ctx)
    }

    #[cfg(any(
        target_os = "android",
        target_os = "ios",
        all(target_family = "wasm", not(target_os = "wasi"))
    ))]
    fn load_local(ctx: &mut CallContext) -> Result<(Arc<Self>, bool)> {
        Ok((Self::fixed(ctx, b"UTC", 0)?, true))
    }

    #[cfg(not(any(
        windows,
        target_os = "android",
        target_os = "ios",
        all(target_family = "wasm", not(target_os = "wasi"))
    )))]
    fn load_local(ctx: &mut CallContext) -> Result<(Arc<Self>, bool)> {
        let tz = LOCAL_TZ.get_or_init(|| std::env::var_os("TZ"));
        Self::load_tz(ctx, tz.as_deref())
    }

    /// Unix and WASI select the local zone from `TZ`. A WASI guest has no
    /// system zone, so it uses UTC when `TZ` is unset rather than reading an
    /// `/etc/localtime` that a host happened to expose. The flag reports
    /// whether the result may be kept for the rest of the process.
    #[cfg(not(any(
        windows,
        target_os = "android",
        target_os = "ios",
        all(target_family = "wasm", not(target_os = "wasi"))
    )))]
    fn load_tz(ctx: &mut CallContext, tz: Option<&std::ffi::OsStr>) -> Result<(Arc<Self>, bool)> {
        let mut unreadable = false;
        let zone = match tz {
            #[cfg(not(target_os = "wasi"))]
            None => Self::file(ctx, Path::new("/etc/localtime"), &mut unreadable)?,
            #[cfg(target_os = "wasi")]
            None => None,
            Some(tz) => {
                let tz = tz.as_encoded_bytes();
                let tz = tz.strip_prefix(b":").unwrap_or(tz);
                if tz.starts_with(b"/") {
                    #[cfg(any(unix, target_os = "wasi"))]
                    let path = {
                        #[cfg(unix)]
                        use std::os::unix::ffi::OsStrExt;
                        #[cfg(target_os = "wasi")]
                        use std::os::wasi::ffi::OsStrExt;
                        Some(Path::new(std::ffi::OsStr::from_bytes(tz)))
                    };
                    #[cfg(not(any(unix, target_os = "wasi")))]
                    let path = std::str::from_utf8(tz).ok().map(Path::new);
                    match path {
                        Some(path) => Self::file(ctx, path, &mut unreadable)?,
                        None => None,
                    }
                } else if !tz.is_empty() && tz != b"UTC" {
                    Self::search(ctx, tz, false, &mut unreadable)?
                } else {
                    None
                }
            }
        };
        match zone {
            Some(zone) => Ok((zone, true)),
            None => Ok((Self::fixed(ctx, b"UTC", 0)?, !unreadable)),
        }
    }

    pub fn parse(ctx: &mut CallContext, value: &Value) -> Result<Option<Arc<Self>>> {
        use crate::value::Kind;
        let bytes = match &value.0 {
            Kind::Nil => return Ok(None),
            Kind::Bytes(b) => b.data(),
            _ => return Err(Error::new(ErrorKind::Argument, "invalid timezone spec")),
        };
        // Go quotes the unknown name; the scan below has already charged for reading it.
        let unknown = || {
            let mut message = b"invalid timezone ".to_vec();
            crate::shapes::quote(bytes, &mut message);
            Error::new(
                ErrorKind::Argument,
                String::from_utf8_lossy(&message).into_owned(),
            )
        };
        let mut previous = 0;
        for chunk in bytes.chunks(1024) {
            ctx.charge(1)?;
            ctx.checkpoint()?;
            for &byte in chunk {
                if byte == b'.' && previous == b'.' {
                    return Err(unknown());
                }
                previous = byte;
            }
        }
        // Installed zone databases use filesystem paths; longer paths cannot name an entry.
        if bytes.len() > 4096 {
            return Err(unknown());
        }
        if bytes.is_empty()
            || [b"UTC".as_slice(), b"GMT", b"Z"]
                .iter()
                .any(|key| bytes.eq_ignore_ascii_case(key))
        {
            return Ok(None);
        }
        if bytes.eq_ignore_ascii_case(b"LOCAL") {
            return Self::local(ctx).map(Some);
        }
        if let [sign @ (b'+' | b'-'), a, b, b':', c, d] = bytes {
            let pair = |part: &[u8]| -> Result<i32> {
                std::str::from_utf8(part)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| Error::new(ErrorKind::Argument, "invalid timezone offset"))
            };
            let offset = (pair(&[*a, *b])? * 3600 + pair(&[*c, *d])? * 60)
                * if *sign == b'-' { -1 } else { 1 };
            return Self::fixed(ctx, bytes, offset).map(Some);
        }
        if matches!(bytes.first(), Some(b'/' | b'\\')) {
            return Err(unknown());
        }
        Self::named(ctx, bytes)?.map(Some).ok_or_else(unknown)
    }

    /// Resolves a zone by name. As with [`Self::local`], a zone is loaded
    /// once per process outside any call's quotas and kept, and each
    /// resolution charges `ctx` for its own handle on the shared data, so
    /// it costs the same in every call. A name no source holds is kept as
    /// absent. When a source exists but yields no zone, the result, even one
    /// a later source supplied, serves only this resolution, and the next
    /// one searches again. Once the cache is full, or a zone would not fit
    /// in what it has left, the name loads in `ctx` under its quotas instead.
    fn named(ctx: &mut CallContext, name: &[u8]) -> Result<Option<Arc<Self>>> {
        Self::named_in(&NAMED, ctx, name, |ctx, name, unreadable| {
            Self::search(ctx, name, true, unreadable)
        })
    }

    /// [`Self::named`] with its cache and its search over the zone sources
    /// given, so tests can use their own.
    fn named_in(
        cache: &Actor<Named>,
        ctx: &mut CallContext,
        name: &[u8],
        search: Search,
    ) -> Result<Option<Arc<Self>>> {
        ctx.checkpoint()?;
        let (kept, room) = cache.with(|named| (named.zones.get(name).cloned(), named.room(name)));
        if let Some(kept) = kept {
            return kept.map(|zone| Self::share(ctx, &zone)).transpose();
        }
        let Some(room) = room else {
            return search(ctx, name, &mut false);
        };
        let mut host = CallContext::new(CallOptions {
            limits: Limits {
                steps: None,
                memory_bytes: Some(room),
                ..Limits::default()
            },
            cancellation: ctx.options.cancellation.clone(),
            deadline: ctx.options.deadline,
            ..CallOptions::default()
        });
        let mut unreadable = false;
        let zone = match search(&mut host, name, &mut unreadable) {
            Ok(zone) => zone,
            Err(error) if error.kind == ErrorKind::Memory => {
                drop(host);
                return search(ctx, name, &mut false);
            }
            Err(error) => {
                // An unmetered load stops only for this call's cancellation or
                // deadline, or a failed host operation; latch it here as well.
                ctx.checkpoint()?;
                return ctx.fail(error.kind, error.message);
            }
        };
        let zone = if !unreadable {
            let size = host.stats().retained_memory_bytes;
            cache.with(|named| named.insert(name, zone, size))
        } else {
            zone
        };
        zone.map(|zone| Self::share(ctx, &zone)).transpose()
    }

    pub fn lookup(&self, ctx: &mut CallContext, seconds: i64) -> Result<Offset<'_>> {
        ctx.charge(1)?;
        let bytes = self
            .bytes
            .as_bytes()
            .ok_or(violation("timezone storage must be bytes"))?;
        let Some(info) = self.info else {
            return Ok(Offset {
                name: bytes,
                seconds: self.offset,
                ..Offset::utc()
            });
        };
        if info.count != 0 && seconds < info.when(bytes, 0)? {
            return Ok(Offset {
                end: info.when(bytes, 0)?,
                ..info.offset(ctx, bytes, info.first)?
            });
        }
        let (mut lo, mut hi) = (0, info.count);
        let mut end = i64::MAX;
        while hi.saturating_sub(lo) > 1 {
            ctx.charge(1)?;
            let mid = lo + (hi - lo) / 2;
            let when = info.when(bytes, mid)?;
            if seconds < when {
                end = when;
                hi = mid;
            } else {
                lo = mid;
            }
        }
        let start = if info.count == 0 {
            i64::MIN
        } else {
            info.when(bytes, lo)?
        };
        if (info.count == 0 || lo == info.count - 1)
            && let Some(rules) = &self.rules
        {
            return Ok(rules.lookup(bytes, start, seconds)?);
        }
        let index = if info.count == 0 {
            0
        } else {
            *bytes.at(info.indices + lo)? as usize
        };
        Ok(Offset {
            start,
            end,
            ..info.offset(ctx, bytes, index)?
        })
    }

    pub fn calendar(&self, ctx: &mut CallContext, parts: [i64; 6]) -> Result<i64> {
        let mut unix = calendar::normalized(parts);
        let offset = self.lookup(ctx, unix)?;
        if offset.seconds != 0 {
            let utc = unix.wrapping_sub(i64::from(offset.seconds));
            let seconds = if utc < offset.start || utc >= offset.end {
                self.lookup(ctx, utc)?.seconds
            } else {
                offset.seconds
            };
            unix = unix.wrapping_sub(i64::from(seconds));
        }
        Ok(unix)
    }

    pub fn equal_name(ctx: &mut CallContext, left: &[u8], right: &[u8]) -> Result<bool> {
        if left.len() != right.len() {
            return Ok(false);
        }
        for (a, b) in left.chunks(1024).zip(right.chunks(1024)) {
            ctx.charge(1)?;
            ctx.checkpoint()?;
            if a != b {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn lookup_name(
        &self,
        ctx: &mut CallContext,
        name: &[u8],
        seconds: i64,
    ) -> Result<Option<i32>> {
        let bytes = self
            .bytes
            .as_bytes()
            .ok_or(violation("timezone storage must be bytes"))?;
        let Some(info) = self.info else {
            return Ok(Self::equal_name(ctx, bytes, name)?.then_some(self.offset));
        };
        let mut fallback = None;
        for index in 0..info.zone_count {
            ctx.charge(1)?;
            let candidate = info.offset(ctx, bytes, index)?;
            if Self::equal_name(ctx, candidate.name, name)? {
                fallback.get_or_insert(candidate.seconds);
                let active =
                    self.lookup(ctx, seconds.wrapping_sub(i64::from(candidate.seconds)))?;
                if Self::equal_name(ctx, active.name, name)? {
                    return Ok(Some(active.seconds));
                }
            }
        }
        Ok(fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CallOptions, Limits};

    #[test]
    fn bundled_zones_match_the_pinned_go_database_at_all_recorded_instants() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/timezone-cases.json")).unwrap();
        assert_eq!(cases.as_array().unwrap().len(), 598);
        for case in cases.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let mut ctx = CallContext::new(CallOptions::default());
            let zone = Zone::bundled(&mut ctx, name.as_bytes()).unwrap().unwrap();
            for sample in case["samples"].as_array().unwrap() {
                let instant = sample[0].as_i64().unwrap();
                let actual = zone.lookup(&mut ctx, instant).unwrap();
                assert_eq!(
                    i64::from(actual.seconds),
                    sample[1].as_i64().unwrap(),
                    "{name} at {instant}"
                );
                // The language's canonical GMT spelling selects UTC before a database lookup.
                let expected_name = if name == "GMT" {
                    b"GMT".as_slice()
                } else {
                    sample[2].as_str().unwrap().as_bytes()
                };
                assert_eq!(actual.name, expected_name, "{name} at {instant}");
                assert_eq!(
                    actual.dst,
                    sample[3].as_bool().unwrap(),
                    "{name} at {instant}"
                );
            }
            let size = zone.bytes.as_bytes().unwrap().len();
            assert!(
                ctx.stats().peak_memory_bytes < size + 512,
                "{name}: {:?}",
                ctx.stats()
            );
            drop(zone);
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
        }
    }

    #[test]
    fn fallback_loading_propagates_limits_and_never_caches_failed_calls() {
        for (limits, kind) in [
            (
                Limits {
                    steps: Some(32),
                    ..Limits::default()
                },
                ErrorKind::Steps,
            ),
            (
                Limits {
                    memory_bytes: Some(0),
                    ..Limits::default()
                },
                ErrorKind::Memory,
            ),
        ] {
            let mut ctx = CallContext::new(CallOptions {
                limits,
                ..CallOptions::default()
            });
            assert_eq!(
                Zone::bundled(&mut ctx, b"Pacific/Auckland")
                    .unwrap_err()
                    .kind,
                kind
            );
            assert_eq!(ctx.stats().retained_memory_bytes, 0);
            assert_eq!(ctx.charge(0).unwrap_err().kind, kind);
        }
        let mut ctx = CallContext::new(CallOptions::default());
        assert!(
            Zone::bundled(&mut ctx, b"Pacific/Auckland")
                .unwrap()
                .is_some()
        );
        assert!(Zone::bundled(&mut ctx, b"Not/AZone").unwrap().is_none());
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
    }

    fn named(name: &str) -> Value {
        Value::bytes(name.as_bytes().to_vec())
    }

    #[test]
    fn named_zones_load_once_and_charge_every_resolution() {
        let name = named("Pacific/Chatham");
        let mut first = CallContext::new(CallOptions::default());
        let a = Zone::parse(&mut first, &name).unwrap().unwrap();
        let charged = first.stats().retained_memory_bytes;
        let steps = first.stats().steps;
        assert!(charged > a.bytes.as_bytes().unwrap().len(), "{charged}");
        let b = Zone::parse(&mut first, &name).unwrap().unwrap();
        assert_eq!(first.stats().retained_memory_bytes, 2 * charged);
        assert_eq!(first.stats().steps, 2 * steps);
        let mut second = CallContext::new(CallOptions::default());
        let c = Zone::parse(&mut second, &name).unwrap().unwrap();
        // Loading is host work, so the first resolution costs what later ones do.
        assert_eq!(second.stats().steps, steps);
        assert_eq!(second.stats().retained_memory_bytes, charged);
        let kept = NAMED.with(|named| named.zones.get(b"Pacific/Chatham".as_slice()).cloned());
        let kept = kept.unwrap().unwrap();
        assert!(
            [&a, &b, &c]
                .iter()
                .all(|zone| storage(zone) == storage(&kept))
        );
        let offset = c.lookup(&mut second, 1_719_792_000).unwrap();
        assert_eq!((offset.name, offset.seconds), (b"+1245".as_slice(), 45900));
        drop((a, b));
        assert_eq!(first.stats().retained_memory_bytes, 0);
        drop(c);
        assert_eq!(second.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn named_zone_resolution_observes_quotas_cancellation_and_deadlines() {
        let name = named("Asia/Kathmandu");
        let mut setup = CallContext::new(CallOptions::default());
        let zone = Zone::parse(&mut setup, &name).unwrap().unwrap();
        let charged = setup.stats().retained_memory_bytes;
        let mut small = CallContext::new(local_options(Limits {
            memory_bytes: Some(charged - 1),
            ..Limits::default()
        }));
        assert_eq!(
            Zone::parse(&mut small, &name).unwrap_err().kind,
            ErrorKind::Memory
        );
        assert_eq!(small.stats().retained_memory_bytes, 0);
        assert_eq!(small.charge(0).unwrap_err().kind, ErrorKind::Memory);
        let mut exact = CallContext::new(local_options(Limits {
            memory_bytes: Some(charged),
            ..Limits::default()
        }));
        let fitted = Zone::parse(&mut exact, &name).unwrap().unwrap();
        assert_eq!(storage(&fitted), storage(&zone));
        let options = CallOptions::default();
        options.cancellation.cancel();
        let mut cancelled = CallContext::new(options);
        assert_eq!(
            Zone::named(&mut cancelled, b"Asia/Kolkata")
                .unwrap_err()
                .kind,
            ErrorKind::Cancelled
        );
        let mut late = CallContext::new(CallOptions {
            deadline: Some(std::time::Instant::now()),
            ..CallOptions::default()
        });
        assert_eq!(
            Zone::named(&mut late, b"Asia/Kolkata").unwrap_err().kind,
            ErrorKind::Deadline
        );
        assert_eq!(cancelled.stats().retained_memory_bytes, 0);
        assert_eq!(late.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn named_zones_keep_absent_names_and_load_in_the_call_once_full() {
        let cache = Actor::new(Named::new());
        let mut ctx = CallContext::new(CallOptions::default());
        assert!(
            Zone::named_in(&cache, &mut ctx, b"Not/AZone", search)
                .unwrap()
                .is_none()
        );
        assert!(
            Zone::named_in(&cache, &mut ctx, b"Europe/Paris", search)
                .unwrap()
                .is_some()
        );
        assert_eq!(cache.with(|named| named.zones.len()), 2);
        assert!(cache.with(|named| named.zones[b"Not/AZone".as_slice()].is_none()));
        assert_eq!(ctx.stats().steps, 0);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);

        // With too little room left for the zone, the call loads it under
        // its own quotas and the cache stays as it was.
        cache.with(|named| named.bytes = NAMED_BYTES - NAMED_ENTRY_BYTES - 111);
        let zone = Zone::named_in(&cache, &mut ctx, b"Europe/Rome", search)
            .unwrap()
            .unwrap();
        assert!(ctx.stats().steps > 0);
        assert_eq!(cache.with(|named| named.zones.len()), 2);
        let offset = zone.lookup(&mut ctx, 1_719_792_000).unwrap();
        assert_eq!((offset.name, offset.seconds), (b"CEST".as_slice(), 7200));
        drop(zone);

        // A full cache sends every new name to the call, quotas included.
        cache.with(|named| {
            named.bytes = 0;
            for index in 0..NAMED_ENTRIES {
                named
                    .zones
                    .insert(format!("Filler/{index}").as_bytes().into(), None);
            }
        });
        let mut tight = CallContext::new(local_options(Limits {
            steps: Some(8),
            ..Limits::default()
        }));
        assert_eq!(
            Zone::named_in(&cache, &mut tight, b"Europe/Rome", search)
                .unwrap_err()
                .kind,
            ErrorKind::Steps
        );
        assert!(
            Zone::named_in(&cache, &mut ctx, b"Europe/Rome", search)
                .unwrap()
                .is_some()
        );
        assert_eq!(cache.with(|named| named.zones.len()), NAMED_ENTRIES + 2);
        assert!(
            Zone::named_in(&cache, &mut ctx, b"Europe/Paris", search)
                .unwrap()
                .is_some()
        );
    }

    fn search(
        ctx: &mut CallContext,
        name: &[u8],
        unreadable: &mut bool,
    ) -> Result<Option<Arc<Zone>>> {
        Zone::search(ctx, name, true, unreadable)
    }

    #[test]
    fn named_zones_found_past_an_unreadable_source_serve_one_resolution() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        fn unreadable_first(
            ctx: &mut CallContext,
            name: &[u8],
            unreadable: &mut bool,
        ) -> Result<Option<Arc<Zone>>> {
            SEARCHES.fetch_add(1, Ordering::Relaxed);
            *unreadable = true;
            Zone::search(ctx, name, true, &mut false)
        }
        let cache = Actor::new(Named::new());
        let mut ctx = CallContext::new(CallOptions::default());
        for name in [b"Europe/Oslo".as_slice(), b"Not/AZone", b"Europe/Oslo"] {
            Zone::named_in(&cache, &mut ctx, name, unreadable_first).unwrap();
        }
        assert_eq!(SEARCHES.load(Ordering::Relaxed), 3);
        assert!(cache.with(|named| named.zones.is_empty()));
        let oslo = Zone::named_in(&cache, &mut ctx, b"Europe/Oslo", unreadable_first)
            .unwrap()
            .unwrap();
        let offset = oslo.lookup(&mut ctx, 1_719_792_000).unwrap();
        assert_eq!((offset.name, offset.seconds), (b"CEST".as_slice(), 7200));
        // Once the sources read cleanly, the zone is kept.
        assert!(
            Zone::named_in(&cache, &mut ctx, b"Europe/Oslo", search)
                .unwrap()
                .is_some()
        );
        assert_eq!(cache.with(|named| named.zones.len()), 1);
    }

    #[test]
    fn named_zone_insertion_keeps_the_first_zone_and_its_bounds() {
        let mut named = Named::new();
        let mut ctx = CallContext::new(CallOptions::default());
        let first = Zone::fixed(&mut ctx, b"A", 60).unwrap();
        let second = Zone::fixed(&mut ctx, b"B", 120).unwrap();
        let kept = named.insert(b"Zone", Some(first.clone()), 100).unwrap();
        assert!(Arc::ptr_eq(&kept, &first));
        let kept = named.insert(b"Zone", Some(second.clone()), 100).unwrap();
        assert!(Arc::ptr_eq(&kept, &first));
        assert_eq!(named.bytes, 100 + 4 + NAMED_ENTRY_BYTES);
        let room = named.room(b"Big").unwrap();
        let unkept = named
            .insert(b"Big", Some(second.clone()), room + 1)
            .unwrap();
        assert!(Arc::ptr_eq(&unkept, &second));
        assert!(!named.zones.contains_key(b"Big".as_slice()));
        named.insert(b"Big", Some(second), room);
        assert_eq!(named.bytes, NAMED_BYTES);
        assert_eq!(named.room(b""), None);
    }

    /// Writes `field` over the bytes at `start`.
    fn put<const N: usize>(bytes: &mut [u8], start: usize, field: [u8; N]) {
        *bytes[start..].first_chunk_mut().unwrap() = field;
    }

    fn data(offset: i32, extension: &str) -> Vec<u8> {
        let mut bytes = vec![0; 44];
        put(&mut bytes, 0, *b"TZif");
        put(&mut bytes, 36, 1u32.to_be_bytes());
        put(&mut bytes, 40, 4u32.to_be_bytes());
        bytes.extend_from_slice(&offset.to_be_bytes());
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(b"STD\0");
        if !extension.is_empty() {
            bytes.push(b'\n');
            bytes.extend_from_slice(extension.as_bytes());
            bytes.push(b'\n');
        }
        bytes
    }

    #[test]
    fn independent_transition_instants_cover_both_hemispheres() {
        for (extension, cases) in [
            (
                "STD0DST,M3.2.0/2,M11.1.0/2",
                vec![
                    (1710035999, 0, false),
                    (1710036000, 3600, true),
                    (1730595599, 3600, true),
                    (1730595600, 0, false),
                ],
            ),
            (
                "AEST-10AEDT,M10.1.0,M4.1.0/3",
                vec![(1704067200, 39600, true), (1719792000, 36000, false)],
            ),
        ] {
            let bytes = data(0, extension);
            let mut ctx = CallContext::new(CallOptions::default());
            let (info, rules) = Tzif::parse(&mut ctx, &bytes).unwrap();
            let bytes = ctx.bytes(&bytes).unwrap();
            let zone = Zone::new(&mut ctx, bytes, Some(info), rules, 0).unwrap();
            for (seconds, expected, dst) in cases {
                let actual = zone.lookup(&mut ctx, seconds).unwrap();
                assert_eq!(
                    (actual.seconds, actual.dst),
                    (expected, dst),
                    "{extension} at {seconds}"
                );
            }
        }
    }

    #[test]
    fn malformed_zone_counts_and_indices_return_errors_without_panicking() {
        let original = data(0, "");
        for len in 0..original.len() {
            let mut ctx = CallContext::new(CallOptions::default());
            assert!(
                Tzif::parse(&mut ctx, &original[..len]).is_err(),
                "length {len}"
            );
        }
        for field in [20, 24, 28, 32, 36, 40] {
            let mut bytes = original.clone();
            put(&mut bytes, field, u32::MAX.to_be_bytes());
            let mut ctx = CallContext::new(CallOptions::default());
            assert!(Tzif::parse(&mut ctx, &bytes).is_err(), "count at {field}");
        }
        let mut bytes = original.clone();
        bytes[49] = 4;
        let mut ctx = CallContext::new(CallOptions::default());
        assert!(Tzif::parse(&mut ctx, &bytes).is_err());
    }

    #[test]
    fn zone_parsing_and_name_lookup_bound_work() {
        let mut bytes = data(0, "");
        put(&mut bytes, 36, 10000u32.to_be_bytes());
        bytes.truncate(44);
        bytes.extend_from_slice(&[0; 60000]);
        bytes.extend_from_slice(b"STD\0");
        let options = CallOptions {
            limits: Limits {
                steps: Some(64),
                ..Limits::default()
            },
            ..CallOptions::default()
        };
        let mut ctx = CallContext::new(options.clone());
        assert_eq!(
            Tzif::parse(&mut ctx, &bytes).unwrap_err().kind,
            ErrorKind::Steps
        );

        let bytes = data(0, &format!("STD{}0", "a".repeat(131072)));
        let mut ctx = CallContext::new(options.clone());
        assert_eq!(
            Tzif::parse(&mut ctx, &bytes).unwrap_err().kind,
            ErrorKind::Steps
        );

        let mut bytes = data(0, "");
        put(&mut bytes, 40, 131072u32.to_be_bytes());
        bytes.truncate(50);
        bytes.resize(50 + 131072, b'a');
        let mut setup = CallContext::new(CallOptions::default());
        let (info, rules) = Tzif::parse(&mut setup, &bytes).unwrap();
        let bytes = setup.bytes(&bytes).unwrap();
        let zone = Zone::new(&mut setup, bytes, Some(info), rules, 0).unwrap();
        let mut ctx = CallContext::new(options);
        assert!(matches!(zone.lookup(&mut ctx, 0), Err(error) if error.kind == ErrorKind::Steps));
    }

    #[test]
    fn timezone_import_charges_full_host_capacity_and_releases_it() {
        let mut bytes = Vec::with_capacity(65536);
        bytes.extend_from_slice(&data(3600, ""));
        let mut setup = CallContext::new(CallOptions::default());
        let (info, rules) = Tzif::parse(&mut setup, &bytes).unwrap();
        let host = Arc::new(Zone {
            bytes: Value::bytes(bytes),
            info: Some(info),
            rules,
            offset: 0,
            header: None,
        });
        let mut ctx = CallContext::new(CallOptions::default());
        let imported = Zone::import(&mut ctx, &host).unwrap();
        assert!(ctx.stats().retained_memory_bytes >= 65536);
        let clone = Zone::import(&mut ctx, &imported).unwrap();
        drop(imported);
        assert!(ctx.stats().retained_memory_bytes >= 65536);
        drop(clone);
        assert_eq!(ctx.stats().retained_memory_bytes, 0);
        let mut small = CallContext::new(CallOptions {
            limits: Limits {
                memory_bytes: Some(65535),
                ..Limits::default()
            },
            ..CallOptions::default()
        });
        assert_eq!(
            Zone::import(&mut small, &host).unwrap_err().kind,
            ErrorKind::Memory
        );
    }

    fn storage(zone: &Zone) -> *const u8 {
        zone.bytes.as_bytes().unwrap().as_ptr()
    }

    fn local_options(limits: Limits) -> CallOptions {
        CallOptions {
            limits,
            ..CallOptions::default()
        }
    }

    #[test]
    fn local_zone_loads_once_and_charges_every_resolution() {
        let mut first = CallContext::new(CallOptions::default());
        let a = Zone::local(&mut first).unwrap();
        let charged = first.stats().retained_memory_bytes;
        assert!(charged > a.bytes.as_bytes().unwrap().len(), "{charged}");
        let b = Zone::local(&mut first).unwrap();
        assert_eq!(first.stats().retained_memory_bytes, 2 * charged);
        let mut second = CallContext::new(CallOptions::default());
        let c = Zone::local(&mut second).unwrap();
        assert_eq!(second.stats().retained_memory_bytes, charged);
        // Loading is host work, so no resolution charges steps, first or not.
        assert_eq!((first.stats().steps, second.stats().steps), (0, 0));
        assert!([&b, &c].iter().all(|zone| storage(zone) == storage(&a)));
        for instant in [
            i64::MIN,
            -2_000_000_000,
            0,
            1_710_054_000,
            4_000_000_000,
            i64::MAX,
        ] {
            let expected = a.lookup(&mut first, instant).unwrap();
            for zone in [&b, &c] {
                let actual = zone.lookup(&mut second, instant).unwrap();
                assert_eq!(
                    (actual.name, actual.seconds, actual.dst),
                    (expected.name, expected.seconds, expected.dst),
                    "{instant}"
                );
                assert_eq!((actual.start, actual.end), (expected.start, expected.end));
            }
        }
        drop((a, b));
        assert_eq!(first.stats().retained_memory_bytes, 0);
        drop(c);
        assert_eq!(second.stats().retained_memory_bytes, 0);
        let mut unmetered = crate::integer::unlimited_context();
        let shared = Zone::local(&mut unmetered).unwrap();
        assert_eq!(storage(&shared), storage(LOCAL.get().unwrap()));
        assert_eq!(unmetered.stats().retained_memory_bytes, charged);
        assert_eq!(unmetered.stats().steps, 0);
        drop(shared);
        assert_eq!(unmetered.stats().retained_memory_bytes, 0);
    }

    #[test]
    fn local_zone_resolution_observes_quotas_cancellation_and_deadlines() {
        let mut setup = CallContext::new(CallOptions::default());
        let zone = Zone::local(&mut setup).unwrap();
        let charged = setup.stats().retained_memory_bytes;
        let mut small = CallContext::new(local_options(Limits {
            memory_bytes: Some(charged - 1),
            ..Limits::default()
        }));
        assert_eq!(Zone::local(&mut small).unwrap_err().kind, ErrorKind::Memory);
        assert_eq!(small.stats().retained_memory_bytes, 0);
        assert_eq!(small.charge(0).unwrap_err().kind, ErrorKind::Memory);
        let mut exact = CallContext::new(local_options(Limits {
            memory_bytes: Some(charged),
            steps: Some(0),
            ..Limits::default()
        }));
        let fitted = Zone::local(&mut exact).unwrap();
        assert_eq!(storage(&fitted), storage(&zone));
        let options = CallOptions::default();
        options.cancellation.cancel();
        let mut cancelled = CallContext::new(options);
        assert_eq!(
            Zone::local(&mut cancelled).unwrap_err().kind,
            ErrorKind::Cancelled
        );
        assert_eq!(cancelled.charge(0).unwrap_err().kind, ErrorKind::Cancelled);
        let mut late = CallContext::new(CallOptions {
            deadline: Some(std::time::Instant::now()),
            ..CallOptions::default()
        });
        assert_eq!(
            Zone::local(&mut late).unwrap_err().kind,
            ErrorKind::Deadline
        );
        assert_eq!(cancelled.stats().retained_memory_bytes, 0);
        assert_eq!(late.stats().retained_memory_bytes, 0);
    }

    #[cfg(not(any(
        windows,
        target_os = "android",
        target_os = "ios",
        all(target_family = "wasm", not(target_os = "wasi"))
    )))]
    #[test]
    fn local_zone_keeps_loaded_and_absent_sources_but_retries_unreadable_ones() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".cache/tmp")
            .join(format!(
                "local-zones-{nanos}-{}",
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        std::fs::create_dir_all(root.join("folder")).unwrap();
        std::fs::write(root.join("valid"), data(3600, "")).unwrap();
        std::fs::write(root.join("malformed"), b"TZif2 truncated").unwrap();
        let path = |name: &str| root.join(name).into_os_string();
        let mut colon = std::ffi::OsString::from(":");
        colon.push(path("valid"));
        for (tz, expected, lasting) in [
            ("".into(), ("UTC", 0), true),
            ("UTC".into(), ("UTC", 0), true),
            (":UTC".into(), ("UTC", 0), true),
            (path("valid"), ("STD", 3600), true),
            (colon, ("STD", 3600), true),
            ("America/New_York".into(), ("EST", -18000), true),
            // Nothing exists where these point, so UTC is the lasting answer.
            (path("missing"), ("UTC", 0), true),
            (path("valid/child"), ("UTC", 0), true),
            ("Not/AZone".into(), ("UTC", 0), true),
            // These exist but yield no zone, so the next resolution retries.
            (path("malformed"), ("UTC", 0), false),
            (path("folder"), ("UTC", 0), false),
        ] {
            let mut ctx = crate::integer::unlimited_context();
            let (zone, kept) = Zone::load_tz(&mut ctx, Some(&tz)).unwrap();
            let offset = zone.lookup(&mut ctx, 0).unwrap();
            assert_eq!(
                (offset.name, offset.seconds, kept),
                (expected.0.as_bytes(), expected.1, lasting),
                "{tz:?}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn duplicate_abbreviations_resolve_the_active_offset_before_falling_back() {
        let mut bytes = vec![0; 44];
        put(&mut bytes, 0, *b"TZif");
        put(&mut bytes, 32, 2u32.to_be_bytes());
        put(&mut bytes, 36, 3u32.to_be_bytes());
        put(&mut bytes, 40, 8u32.to_be_bytes());
        bytes.extend_from_slice(&0i32.to_be_bytes());
        bytes.extend_from_slice(&1710000000i32.to_be_bytes());
        bytes.extend_from_slice(&[0, 1]);
        for (offset, dst, name) in [(3600i32, 0, 0), (7200, 1, 0), (1800, 0, 4)] {
            bytes.extend_from_slice(&offset.to_be_bytes());
            bytes.extend_from_slice(&[dst, name]);
        }
        bytes.extend_from_slice(b"XXX\0YYY\0");
        let mut ctx = CallContext::new(CallOptions::default());
        let (info, rules) = Tzif::parse(&mut ctx, &bytes).unwrap();
        let bytes = ctx.bytes(&bytes).unwrap();
        let zone = Zone::new(&mut ctx, bytes, Some(info), rules, 0).unwrap();
        for (name, seconds, expected) in [
            (b"XXX", 1704067200, Some(3600)),
            (b"XXX", 1719792000, Some(7200)),
            (b"YYY", 1719792000, Some(1800)),
            (b"ZZZ", 1719792000, None),
        ] {
            assert_eq!(zone.lookup_name(&mut ctx, name, seconds).unwrap(), expected);
        }
    }

    #[test]
    fn abbreviation_lookup_bounds_long_names_and_zone_tables() {
        let mut setup = CallContext::new(CallOptions::default());
        let options = CallOptions {
            limits: Limits {
                steps: Some(64),
                ..Limits::default()
            },
            ..CallOptions::default()
        };
        let name = vec![b'X'; 131072];
        let zone = Zone::fixed(&mut setup, &name, 0).unwrap();
        let mut ctx = CallContext::new(options.clone());
        assert_eq!(
            zone.lookup_name(&mut ctx, &name, 0).unwrap_err().kind,
            ErrorKind::Steps
        );

        let mut bytes = data(0, "");
        put(&mut bytes, 36, 10000u32.to_be_bytes());
        bytes.truncate(44);
        bytes.extend_from_slice(&[0; 60000]);
        bytes.extend_from_slice(b"STD\0");
        let (info, rules) = Tzif::parse(&mut setup, &bytes).unwrap();
        let bytes = setup.bytes(&bytes).unwrap();
        let zone = Zone::new(&mut setup, bytes, Some(info), rules, 0).unwrap();
        let mut ctx = CallContext::new(options);
        assert_eq!(
            zone.lookup_name(&mut ctx, b"XXX", 0).unwrap_err().kind,
            ErrorKind::Steps
        );
    }
}
