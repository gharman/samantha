//! Read and write the project's statics in the memory of the running program.
//!
//! `debuginfo` says where a static is and how its type is laid out. This module walks
//! from there to one value. The rules that keep it sound:
//!
//! - An atomic is read and written with atomic operations.
//! - Data in a `Mutex` or `RwLock` is touched only while Samantha holds that lock. She
//!   takes it with a bounded try, so she never waits for the program for long.
//! - A `LazyLock` or `OnceLock` is read only after its initialization is complete.
//! - Everything else is read-only. In writable memory without a lock it can be a
//!   `static mut`, so only plain numbers are read there, and no pointer is followed.
//! - A write stores only a value that is valid for the type. Types with rules of their
//!   own (`NonZero`, `Duration`, a map, a type from another crate) are not entered, and
//!   neither is a union: nothing says which of its fields is valid.
//! - Fields next to a raw pointer are read-only. Unsafe code can trust such a length or
//!   index.
//! - A reference is made only to an aligned address: a packed struct can hold others.

use std::cell::Cell;
use std::sync::atomic::{
    AtomicBool, AtomicI16, AtomicI32, AtomicI64, AtomicI8, AtomicU16, AtomicU32, AtomicU64,
    AtomicU8, Ordering,
};
use std::sync::{Mutex, Once, OnceLock, RwLock, TryLockError};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::debuginfo::{DebugInfo, Encoding, Field, Static, Type, TypeId, Variants};
use crate::util::{clip, guarded, repr};
use crate::value::{KnobValue, Scalar};

const MAX_DEPTH: usize = 4;
const MAX_CHILDREN: usize = 100;
const MAX_ITEMS: usize = 32;
/// The most that one lock can hold up a look at all statics, and all locks together.
const LOOK_WAIT: Duration = Duration::from_millis(250);
const LOOK_TOTAL: Duration = Duration::from_secs(1);
/// How long one read or write waits for a lock.
const OPERATION_WAIT: Duration = Duration::from_secs(1);
/// How long she waits for a lock while she holds another one. The program can want the
/// two in the other order, and then it waits for her.
const NESTED_WAIT: Duration = Duration::from_millis(10);

pub(crate) const LOCKED: &str = "locked by the program";
const NOT_READY: &str = "not initialized yet";

/// One step from a value to a part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// A field by its name, or the current variant of an enum.
    Name(String),
    Index(usize),
}

/// A place in the live map: a static and the way to one of its parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Location {
    root: usize,
    steps: Vec<Step>,
}

pub(crate) struct Entry {
    pub path: String,
    pub location: Location,
    pub type_name: String,
    pub preview: String,
    pub mutable: bool,
}

#[derive(Default)]
pub(crate) struct LiveMap {
    info: DebugInfo,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// No lock, and the program can change it at any moment.
    Racy,
    /// Shared data that no one changes.
    Frozen,
    /// Samantha holds the lock around it.
    Held { exclusive: bool, poisoned: bool },
}

#[derive(Clone, Copy)]
struct Place {
    address: usize,
    ty: TypeId,
    state: State,
    /// An atomic here is in writable memory.
    writable: bool,
}

struct Access {
    exclusive: bool,
    wait: Duration,
    deadline: Instant,
    /// The locks that she holds now.
    held: Cell<usize>,
}

enum Kind<'a> {
    Mutex(Field),
    RwLock(Field),
    /// Offset of the `Once`, and the value that it guards.
    Once(u64, Field),
    Boxed(TypeId),
    /// Offset of the pointer, and the data behind it.
    Arc(u64, Field),
    Shared(TypeId),
    Number(Encoding, u64),
    Atomic(Encoding, u64),
    Text,
    StaticText,
    List {
        pointer: u64,
        length: u64,
        element: TypeId,
    },
    Array(TypeId, u64),
    Record(&'a [Field]),
    Choice(&'a [(String, i128)], u64),
    Enum(&'a Variants),
    Opaque,
}

type Work<'w> = &'w mut dyn FnMut(Place) -> Result<(), String>;

impl LiveMap {
    pub(crate) fn new(info: DebugInfo) -> Self {
        Self { info }
    }

    /// Every static and its parts, with a preview of the values.
    pub(crate) fn look(&self, limit: usize) -> Vec<Entry> {
        let access = Access {
            exclusive: false,
            wait: LOOK_WAIT,
            deadline: Instant::now() + LOOK_TOTAL,
            held: Cell::new(0),
        };
        let mut found = Vec::new();
        for (root, item) in self.info.statics.iter().enumerate() {
            if self.is_of_interest(item) {
                let location = Location {
                    root,
                    steps: Vec::new(),
                };
                let path = format!("static:{}", item.path);
                self.expand(
                    self.root(item),
                    path,
                    location,
                    0,
                    &access,
                    limit,
                    &mut found,
                );
            }
        }
        found
    }

    /// The number of statics that `look` shows.
    pub(crate) fn len(&self) -> usize {
        let statics = self.info.statics.iter();
        statics.filter(|item| self.is_of_interest(item)).count()
    }

    /// A preview of one place, and its value when it is a plain one.
    pub(crate) fn read(&self, location: &Location) -> Result<(Option<Scalar>, String), String> {
        let mut result = (None, String::new());
        self.at(location, false, &mut |place| {
            result = (self.scalar(place), self.preview(place, 0, &no_wait()));
            Ok(())
        })?;
        Ok(result)
    }

    /// Set one place. Returns the value as the type holds it.
    pub(crate) fn write(&self, location: &Location, value: &Scalar) -> Result<Scalar, String> {
        let mut stored = Err("not assignable".to_string());
        self.at(location, true, &mut |place| {
            stored = self.store(place, value);
            Ok(())
        })?;
        stored
    }

    fn at(&self, location: &Location, exclusive: bool, work: Work) -> Result<(), String> {
        let item = self
            .info
            .statics
            .get(location.root)
            .ok_or("no such static")?;
        let access = Access {
            exclusive,
            wait: OPERATION_WAIT,
            deadline: Instant::now() + OPERATION_WAIT,
            held: Cell::new(0),
        };
        loop {
            let result = self.walk(self.root(item), &location.steps, &access, work);
            // Only a lock inside another one gives up before the deadline. Let go of the
            // outer one for a moment, then try both again. `work` did not run yet.
            if result != Err(LOCKED.into()) || Instant::now() >= access.deadline {
                return result;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn root(&self, item: &Static) -> Place {
        Place {
            address: item.address as usize,
            ty: item.ty,
            state: if item.writable {
                State::Racy
            } else {
                State::Frozen
            },
            writable: item.writable,
        }
    }

    /// Macros of other crates put statics in the project's functions; those of a type
    /// that Samantha cannot read are noise.
    fn is_of_interest(&self, item: &Static) -> bool {
        !matches!(self.kind(item.ty), Kind::Opaque) || self.is_unknown_lock(item.ty)
    }

    fn is_unknown_lock(&self, ty: TypeId) -> bool {
        let name = short_name(&self.info.name(ty));
        matches!(self.kind(ty), Kind::Opaque)
            && (name.starts_with("Mutex<")
                || name.starts_with("RwLock<")
                || name.starts_with("ReentrantLock<"))
    }

    #[allow(clippy::too_many_arguments)]
    fn expand(
        &self,
        place: Place,
        path: String,
        location: Location,
        depth: usize,
        access: &Access,
        limit: usize,
        found: &mut Vec<Entry>,
    ) {
        if found.len() >= limit {
            return;
        }
        let index = found.len();
        found.push(Entry {
            path: path.clone(),
            location: location.clone(),
            type_name: short_name(&self.info.name(place.ty)),
            preview: String::new(),
            mutable: false,
        });
        // The locks on the way stay held while the parts are read, so that the parts
        // belong together.
        let result = self.walk(place, &[], access, &mut |inner| {
            found[index].preview = self.preview(inner, 0, access);
            found[index].mutable = self.is_mutable(inner);
            if depth < MAX_DEPTH {
                for (step, label, child) in self.children(inner) {
                    let mut location = location.clone();
                    location.steps.push(step);
                    let path = format!("{path}/{label}");
                    self.expand(child, path, location, depth + 1, access, limit, found);
                }
            }
            Ok(())
        });
        if let Err(reason) = result {
            found[index].preview = format!("<{reason}>");
        }
    }

    /// Go through locks and pointers, then along `steps`, and call `work` at the end
    /// while the locks are held.
    fn walk(
        &self,
        place: Place,
        steps: &[Step],
        access: &Access,
        work: Work,
    ) -> Result<(), String> {
        let kind = self.kind(place.ty);
        if place.address % alignment(&kind) != 0 {
            return Err("not aligned in memory".into());
        }
        match kind {
            Kind::Mutex(data) => {
                // SAFETY: the debug information says that a std Mutex is here. Its data
                // field can be unsized, so it is last and the fields before it have the
                // same layout for each T. The reference is used for the lock only.
                let mutex = unsafe { &*(place.address as *const Mutex<()>) };
                let (guard, poisoned) = acquire(access, || mutex.try_lock())?;
                let state = State::Held {
                    exclusive: true,
                    poisoned,
                };
                let inner = inside(place, &data, state);
                let result = access.holding(|| self.walk(inner, steps, access, work));
                drop(guard);
                result
            }
            Kind::RwLock(data) => {
                // SAFETY: as for the Mutex.
                let lock = unsafe { &*(place.address as *const RwLock<()>) };
                let held = |poisoned| State::Held {
                    exclusive: access.exclusive,
                    poisoned,
                };
                if access.exclusive {
                    let (guard, poisoned) = acquire(access, || lock.try_write())?;
                    let inner = inside(place, &data, held(poisoned));
                    let result = access.holding(|| self.walk(inner, steps, access, work));
                    drop(guard);
                    result
                } else {
                    let (guard, poisoned) = acquire(access, || lock.try_read())?;
                    let inner = inside(place, &data, held(poisoned));
                    let result = self.walk(inner, steps, access, work);
                    drop(guard);
                    result
                }
            }
            Kind::Once(once, data) => {
                // SAFETY: the debug information says that a std Once is here.
                let once = unsafe { &*((place.address + once as usize) as *const Once) };
                if !once.is_completed() {
                    return Err(NOT_READY.into());
                }
                self.walk(inside(place, &data, State::Frozen), steps, access, work)
            }
            Kind::Boxed(target) => {
                let address = self.follow(place, 0)?;
                let inner = Place {
                    address,
                    ty: target,
                    state: place.state,
                    writable: true,
                };
                self.walk(inner, steps, access, work)
            }
            Kind::Arc(pointer, data) => {
                let address = self.follow(place, pointer)?;
                let inner = Place {
                    address: address + data.offset as usize,
                    ty: data.ty,
                    // Others can hold the same Arc, so the lock around this one does
                    // not protect the data in it.
                    state: State::Frozen,
                    writable: true,
                };
                self.walk(inner, steps, access, work)
            }
            Kind::Shared(target) => {
                let inner = Place {
                    address: self.follow(place, 0)?,
                    ty: target,
                    state: State::Frozen,
                    writable: false, // a reference can point to read-only memory
                };
                self.walk(inner, steps, access, work)
            }
            _ => match steps.split_first() {
                None => work(place),
                Some((step, rest)) => {
                    let children = self.children(place);
                    let child = children.into_iter().find(|(known, _, _)| known == step);
                    let (_, _, child) = child.ok_or("this part is no longer there")?;
                    self.walk(child, rest, access, work)
                }
            },
        }
    }

    /// The pointer at an offset of a place.
    fn follow(&self, place: Place, offset: u64) -> Result<usize, String> {
        if place.state == State::Racy {
            return Err("behind a pointer without a lock".into());
        }
        // SAFETY: a pointer-sized field of a live value that does not change now: it is
        // frozen, or Samantha holds its lock.
        let address =
            unsafe { ((place.address + offset as usize) as *const usize).read_unaligned() };
        if address == 0 {
            return Err("a null pointer".into());
        }
        Ok(address)
    }

    /// The parts of a value: (step, label in the path, place).
    fn children(&self, place: Place) -> Vec<(Step, String, Place)> {
        let part = |offset: u64, ty: TypeId| Place {
            address: place.address + offset as usize,
            ty,
            ..place
        };
        let fields = |fields: &[Field]| -> Vec<(Step, String, Place)> {
            fields
                .iter()
                .filter(|field| !self.info.name(field.ty).contains("PhantomData<"))
                .take(MAX_CHILDREN)
                .map(|field| {
                    let name = field.name.trim_start_matches("__").to_string();
                    let child = part(field.offset, field.ty);
                    (Step::Name(name.clone()), name, child)
                })
                .collect()
        };
        let items = |base: usize, count: u64, element: TypeId| {
            let size = self.size(element);
            (0..(count as usize).min(MAX_ITEMS))
                .map(|index| {
                    let child = Place {
                        address: base + index * size as usize,
                        ty: element,
                        ..place
                    };
                    (Step::Index(index), format!("[{index}]"), child)
                })
                .collect()
        };
        match self.kind(place.ty) {
            Kind::Record(found) => {
                let mut parts = fields(found);
                if found.iter().any(|field| self.is_raw_pointer(field.ty)) {
                    for (_, _, child) in &mut parts {
                        child.writable = false;
                        if matches!(child.state, State::Held { .. }) {
                            child.state = State::Frozen;
                        }
                    }
                }
                parts
            }
            Kind::Array(element, count) => items(place.address, count, element),
            Kind::List { element, .. } => match self.list(place) {
                Some((base, length)) => items(base, length as u64, element),
                None => Vec::new(),
            },
            Kind::Enum(variants) => match self.variant(place, variants) {
                Some((name, inner, true)) => vec![(Step::Name(name.clone()), name, inner)],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Address and length of a Vec.
    fn list(&self, place: Place) -> Option<(usize, usize)> {
        let Kind::List {
            pointer, length, ..
        } = self.kind(place.ty)
        else {
            return None;
        };
        let base = self.follow(place, pointer).ok()?;
        // SAFETY: as in follow(), which refused a place without a lock.
        let length =
            unsafe { ((place.address + length as usize) as *const usize).read_unaligned() };
        Some((base, length))
    }

    /// The current variant: its name, its data, and whether it has data. A variant with
    /// one unnamed field stands for that field.
    fn variant(&self, place: Place, variants: &Variants) -> Option<(String, Place, bool)> {
        let case = match variants.tag {
            None => variants.cases.first()?,
            Some((offset, ty)) => {
                let size = self.size(ty);
                let tag = Place {
                    address: place.address + offset as usize,
                    ty,
                    ..place
                };
                let bits = read_bits(tag, size)?;
                let mask = u64::MAX >> (64 - 8 * size.clamp(1, 8));
                let same = |value: i128| value as u64 & mask == bits;
                variants
                    .cases
                    .iter()
                    .find(|(value, _)| value.is_some_and(same))
                    .or_else(|| variants.cases.iter().find(|(value, _)| value.is_none()))?
            }
        };
        let field = &case.1;
        let mut inner = Place {
            address: place.address + field.offset as usize,
            ty: field.ty,
            ..place
        };
        let fields = match &self.info.types[field.ty] {
            Type::Struct { fields, .. } => fields.as_slice(),
            _ => &[],
        };
        if let [only] = fields {
            if only.name == "__0" {
                inner.address += only.offset as usize;
                inner.ty = only.ty;
            }
        }
        Some((field.name.clone(), inner, !fields.is_empty()))
    }

    fn is_raw_pointer(&self, ty: TypeId) -> bool {
        let name = self.info.name(ty);
        name.starts_with('*') || name.starts_with("core::ptr::non_null::NonNull<")
    }

    fn size(&self, ty: TypeId) -> u64 {
        match &self.info.types[ty] {
            Type::Base { size, .. } | Type::Struct { size, .. } | Type::Choice { size, .. } => {
                *size
            }
            Type::Pointer { .. } => std::mem::size_of::<usize>() as u64,
            Type::Array { element, count } => self.size(*element) * count,
            Type::Unknown => 0,
        }
    }

    fn is_mutable(&self, place: Place) -> bool {
        match self.kind(place.ty) {
            Kind::Atomic(..) => place.writable,
            Kind::Number(..) | Kind::Text | Kind::Choice(..) => {
                matches!(
                    place.state,
                    State::Held {
                        poisoned: false,
                        ..
                    }
                )
            }
            _ => false,
        }
    }

    /// The value of a place that holds a plain one.
    fn scalar(&self, place: Place) -> Option<Scalar> {
        match self.kind(place.ty) {
            Kind::Atomic(encoding, size) => load_atomic(place.address, encoding, size),
            Kind::Number(encoding, size) => decode(read_bits(place, size)?, encoding, size),
            Kind::Choice(choices, size) => {
                let bits = read_bits(place, size)?;
                let mask = u64::MAX >> (64 - 8 * size.clamp(1, 8));
                let found = choices
                    .iter()
                    .find(|(_, value)| *value as u64 & mask == bits);
                found.map(|(name, _)| Scalar::Str(name.clone()))
            }
            Kind::Text if place.state != State::Racy => {
                // SAFETY: the type is exactly alloc::string::String, made by the same
                // compiler and standard library, and it does not change now.
                Some(Scalar::Str(
                    unsafe { &*(place.address as *const String) }.clone(),
                ))
            }
            Kind::StaticText if place.state != State::Racy => {
                // SAFETY: as above, for a &str.
                Some(Scalar::Str(
                    unsafe { *(place.address as *const &str) }.to_string(),
                ))
            }
            _ => None,
        }
    }

    fn store(&self, place: Place, value: &Scalar) -> Result<Scalar, String> {
        if !self.is_mutable(place) {
            let poisoned = matches!(place.state, State::Held { poisoned: true, .. });
            return Err(if poisoned {
                "the lock is poisoned: a thread panicked while it held it".into()
            } else {
                "not assignable".to_string()
            });
        }
        let exclusive = matches!(
            place.state,
            State::Held {
                exclusive: true,
                ..
            }
        );
        match self.kind(place.ty) {
            Kind::Atomic(encoding, size) => store_atomic(place.address, encoding, size, value),
            _ if !exclusive => Err("not assignable without the lock".into()),
            Kind::Number(encoding, size) => {
                let (bits, stored) = encode(value, encoding, size)?;
                write_bits(place, size, bits);
                Ok(stored)
            }
            Kind::Choice(choices, size) => {
                let wanted = String::from_scalar(value)?;
                let wanted = wanted.rsplit("::").next().unwrap_or_default();
                let found = choices.iter().find(|(name, _)| name == wanted);
                let (name, bits) = found.ok_or_else(|| {
                    let names: Vec<&str> = choices.iter().map(|(name, _)| name.as_str()).collect();
                    format!("{} is not one of {}", value.show(), names.join(", "))
                })?;
                write_bits(place, size, *bits as u64);
                Ok(Scalar::Str(name.clone()))
            }
            Kind::Text => {
                let text = String::from_scalar(value)?;
                // SAFETY: as in scalar(); the lock is held exclusively.
                unsafe { *(place.address as *mut String) = text.clone() };
                Ok(Scalar::Str(text))
            }
            _ => Err("not assignable".into()),
        }
    }

    fn preview(&self, place: Place, depth: usize, access: &Access) -> String {
        if depth > 3 {
            return "...".into();
        }
        let mut shown = String::new();
        let result = self.walk(place, &[], access, &mut |place| {
            shown = self.preview_value(place, depth, access);
            Ok(())
        });
        match result {
            Ok(()) => shown,
            Err(reason) => format!("<{reason}>"),
        }
    }

    fn preview_value(&self, place: Place, depth: usize, access: &Access) -> String {
        let join = |open: &str, close: &str, total: usize| {
            let mut parts: Vec<String> = self
                .children(place)
                .into_iter()
                .take(12)
                .map(|(step, label, child)| {
                    let value = self.preview(child, depth + 1, access);
                    match step {
                        Step::Name(name) if !name.starts_with(|c: char| c.is_ascii_digit()) => {
                            format!("{label}: {value}")
                        }
                        _ => value,
                    }
                })
                .collect();
            if total > parts.len() {
                parts.push(format!("... {total} in total"));
            }
            format!("{open}{}{close}", parts.join(", "))
        };
        let name = || short_name(&self.info.name(place.ty));
        match self.kind(place.ty) {
            Kind::Text | Kind::StaticText => match self.scalar(place) {
                Some(Scalar::Str(text)) => repr(clip(&text, 200)),
                _ => "<text without a lock>".into(),
            },
            Kind::Choice(..) => match self.scalar(place) {
                Some(Scalar::Str(name)) => name,
                _ => "?".into(),
            },
            Kind::Number(..) | Kind::Atomic(..) => {
                self.scalar(place).map_or("?".into(), |value| value.show())
            }
            Kind::Record(fields) if name().starts_with('(') => join("(", ")", fields.len()),
            Kind::Record(fields) => join(&format!("{} {{ ", name()), " }", fields.len()),
            Kind::Array(_, count) => join("[", "]", count as usize),
            Kind::List { .. } => match self.list(place) {
                Some((_, length)) => join("[", "]", length),
                None => "<a list without a lock>".into(),
            },
            Kind::Enum(variants) => match self.variant(place, variants) {
                Some((name, _, false)) => name,
                Some((name, inner, true)) => {
                    format!("{name}({})", self.preview(inner, depth + 1, access))
                }
                None => "?".into(),
            },
            _ if self.is_unknown_lock(place.ty) => {
                format!("<{}: Samantha does not know this lock type>", name())
            }
            _ => format!("<{}>", name()),
        }
    }

    // --- what a type is ---------------------------------------------------------

    fn field(&self, ty: TypeId, name: &str) -> Option<Field> {
        match &self.info.types[ty] {
            Type::Struct { fields, .. } => fields.iter().find(|field| field.name == name).cloned(),
            _ => None,
        }
    }

    fn param(&self, ty: TypeId, name: &str) -> Option<TypeId> {
        match &self.info.types[ty] {
            Type::Struct { params, .. } => params
                .iter()
                .find(|(param, _)| param == name)
                .map(|(_, ty)| *ty),
            _ => None,
        }
    }

    /// From a field through wrappers such as UnsafeCell and ManuallyDrop to the T that
    /// the outer type holds.
    fn unwrap(&self, outer: TypeId, field: &str) -> Option<Field> {
        let wanted = self.param(outer, "T")?;
        let mut current = self.field(outer, field)?;
        for _ in 0..8 {
            if current.ty == wanted {
                return Some(current);
            }
            let next = self
                .field(current.ty, "value")
                .or_else(|| self.field(current.ty, "__0"))?;
            current = Field {
                offset: current.offset + next.offset,
                ..next
            };
        }
        None
    }

    /// The first pointer inside a type: its offset and its target.
    fn pointer_in(&self, ty: TypeId, depth: usize) -> Option<(u64, TypeId)> {
        match &self.info.types[ty] {
            Type::Pointer { target, .. } => Some((0, *target)),
            Type::Struct { fields, .. } if depth < 6 => fields.iter().find_map(|field| {
                let (offset, target) = self.pointer_in(field.ty, depth + 1)?;
                Some((field.offset + offset, target))
            }),
            _ => None,
        }
    }

    fn kind(&self, ty: TypeId) -> Kind<'_> {
        match &self.info.types[ty] {
            Type::Base { size, encoding, .. } => match (encoding, size) {
                (Encoding::Other, _) => Kind::Opaque,
                (Encoding::Float, 4 | 8)
                | (Encoding::Char, 4)
                | (Encoding::Bool, 1)
                | (Encoding::Signed | Encoding::Unsigned, 1 | 2 | 4 | 8) => {
                    Kind::Number(*encoding, *size)
                }
                _ => Kind::Opaque,
            },
            Type::Choice { choices, size, .. } if matches!(size, 1 | 2 | 4 | 8) => {
                Kind::Choice(choices, *size)
            }
            Type::Pointer { name, target } => {
                if name.starts_with("alloc::boxed::Box<") {
                    Kind::Boxed(*target)
                } else if name.starts_with('&') {
                    Kind::Shared(*target)
                } else {
                    Kind::Opaque
                }
            }
            Type::Array { element, count } => Kind::Array(*element, *count),
            Type::Struct {
                name,
                size,
                fields,
                variants,
                is_union,
                ..
            } => self
                .library_kind(ty, name, *size)
                .or_else(|| variants.as_ref().map(Kind::Enum))
                .unwrap_or_else(|| {
                    let own = |name: &str| {
                        let first = name.split("::").next().unwrap_or_default();
                        self.info.crates.iter().any(|known| known == first)
                    };
                    let known = name.starts_with('(') || own(name);
                    if known && !is_union && !fields.is_empty() {
                        Kind::Record(fields)
                    } else {
                        Kind::Opaque
                    }
                }),
            _ => Kind::Opaque,
        }
    }

    /// The types of the standard library that Samantha enters.
    fn library_kind(&self, ty: TypeId, name: &str, size: u64) -> Option<Kind<'_>> {
        let is = |prefixes: &[&str]| prefixes.iter().any(|prefix| name.starts_with(prefix));
        if is(&[
            "std::sync::poison::mutex::Mutex<",
            "std::sync::mutex::Mutex<",
        ]) {
            return self.unwrap(ty, "data").map(Kind::Mutex);
        }
        if is(&[
            "std::sync::poison::rwlock::RwLock<",
            "std::sync::rwlock::RwLock<",
        ]) {
            return self.unwrap(ty, "data").map(Kind::RwLock);
        }
        if is(&[
            "std::sync::lazy_lock::LazyLock<",
            "std::sync::once_lock::OnceLock<",
        ]) {
            let once = self.field(ty, "once")?;
            if !self.info.name(once.ty).ends_with("::Once") {
                return None;
            }
            let data = self
                .unwrap(ty, "data")
                .or_else(|| self.unwrap(ty, "value"))?;
            return Some(Kind::Once(once.offset, data));
        }
        if let Some(rest) = name.strip_prefix("core::sync::atomic::Atomic") {
            // `Atomic<u32>` now, `AtomicU32` before Rust 1.90.
            let kind = rest.trim_matches(['<', '>']).to_lowercase();
            let encoding = match kind.chars().next() {
                _ if kind == "bool" => Encoding::Bool,
                Some('u') => Encoding::Unsigned,
                Some('i') => Encoding::Signed,
                _ => return Some(Kind::Opaque), // AtomicPtr
            };
            return Some(match size {
                1 | 2 | 4 | 8 => Kind::Atomic(encoding, size),
                _ => Kind::Opaque,
            });
        }
        if name == "alloc::string::String" {
            return Some(Kind::Text);
        }
        if name == "&str" {
            return Some(Kind::StaticText);
        }
        if name.starts_with("alloc::vec::Vec<") {
            let buffer = self.field(ty, "buf")?;
            let (offset, _) = self.pointer_in(buffer.ty, 0)?;
            return Some(Kind::List {
                pointer: buffer.offset + offset,
                length: self.field(ty, "len")?.offset,
                element: self.param(ty, "T")?,
            });
        }
        if name.starts_with("alloc::sync::Arc<") {
            let (pointer, target) = self.pointer_in(ty, 0)?;
            let data = self.field(target, "data")?;
            return Some(Kind::Arc(pointer, data));
        }
        None
    }
}

/// The alignment that a place needs because Samantha makes a reference to it.
fn alignment(kind: &Kind) -> usize {
    match kind {
        Kind::Mutex(_) => align_of::<Mutex<()>>(),
        Kind::RwLock(_) => align_of::<RwLock<()>>(),
        Kind::Once(..) => align_of::<Once>(),
        Kind::Text | Kind::StaticText => align_of::<usize>(),
        Kind::Atomic(_, size) => *size as usize,
        _ => 1,
    }
}

impl Access {
    /// Work while she holds a lock of the program. A panic that passed the guard would
    /// poison the lock, so it ends here.
    fn holding(&self, work: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        self.held.set(self.held.get() + 1);
        let result = guarded(work);
        self.held.set(self.held.get() - 1);
        result.unwrap_or_else(Err)
    }
}

fn no_wait() -> Access {
    Access {
        exclusive: false,
        wait: Duration::ZERO,
        deadline: Instant::now(),
        held: Cell::new(0),
    }
}

fn inside(place: Place, field: &Field, state: State) -> Place {
    Place {
        address: place.address + field.offset as usize,
        ty: field.ty,
        state,
        writable: place.writable,
    }
}

/// A bounded try for a lock: (guard, poisoned).
fn acquire<G>(
    access: &Access,
    mut attempt: impl FnMut() -> Result<G, TryLockError<G>>,
) -> Result<(G, bool), String> {
    let wait = if access.held.get() > 0 {
        access.wait.min(NESTED_WAIT)
    } else {
        access.wait
    };
    let until = access.deadline.min(Instant::now() + wait);
    loop {
        match attempt() {
            Ok(guard) => return Ok((guard, false)),
            Err(TryLockError::Poisoned(error)) => return Ok((error.into_inner(), true)),
            Err(TryLockError::WouldBlock) if Instant::now() >= until => {
                return Err(LOCKED.into());
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_micros(200)),
        }
    }
}

/// The bytes of a number. A place without a lock is read atomically.
fn read_bits(place: Place, size: u64) -> Option<u64> {
    let address = place.address;
    if place.state == State::Racy {
        return load_atomic_bits(address, size);
    }
    // SAFETY: a live value of this size that does not change now.
    unsafe {
        Some(match size {
            1 => u64::from((address as *const u8).read()),
            2 => u64::from((address as *const u16).read_unaligned()),
            4 => u64::from((address as *const u32).read_unaligned()),
            8 => (address as *const u64).read_unaligned(),
            _ => return None,
        })
    }
}

/// Only for a place whose lock is held exclusively, with bits that are valid for its type.
fn write_bits(place: Place, size: u64, bits: u64) {
    let address = place.address;
    // SAFETY: see above; store() checked both.
    unsafe {
        match size {
            1 => (address as *mut u8).write(bits as u8),
            2 => (address as *mut u16).write_unaligned(bits as u16),
            4 => (address as *mut u32).write_unaligned(bits as u32),
            8 => (address as *mut u64).write_unaligned(bits),
            _ => {}
        }
    }
}

fn load_atomic_bits(address: usize, size: u64) -> Option<u64> {
    if size == 0 || address % size as usize != 0 {
        return None;
    }
    let order = Ordering::SeqCst;
    // SAFETY: an aligned live static of this size.
    unsafe {
        Some(match size {
            1 => u64::from(AtomicU8::from_ptr(address as *mut u8).load(order)),
            2 => u64::from(AtomicU16::from_ptr(address as *mut u16).load(order)),
            4 => u64::from(AtomicU32::from_ptr(address as *mut u32).load(order)),
            8 => AtomicU64::from_ptr(address as *mut u64).load(order),
            _ => return None,
        })
    }
}

fn load_atomic(address: usize, encoding: Encoding, size: u64) -> Option<Scalar> {
    decode(load_atomic_bits(address, size)?, encoding, size)
}

fn store_atomic(
    address: usize,
    encoding: Encoding,
    size: u64,
    value: &Scalar,
) -> Result<Scalar, String> {
    macro_rules! store {
        ($atomic:ty, $value:ty) => {{
            let value = <$value>::from_scalar(value)?;
            // SAFETY: the debug information says that this atomic is here, and the
            // memory is writable.
            unsafe { <$atomic>::from_ptr(address as *mut $value) }.store(value, Ordering::SeqCst);
            Ok(value.to_scalar())
        }};
    }
    match (encoding, size) {
        (Encoding::Bool, 1) => store!(AtomicBool, bool),
        (Encoding::Unsigned, 1) => store!(AtomicU8, u8),
        (Encoding::Unsigned, 2) => store!(AtomicU16, u16),
        (Encoding::Unsigned, 4) => store!(AtomicU32, u32),
        (Encoding::Unsigned, 8) => store!(AtomicU64, u64),
        (Encoding::Signed, 1) => store!(AtomicI8, i8),
        (Encoding::Signed, 2) => store!(AtomicI16, i16),
        (Encoding::Signed, 4) => store!(AtomicI32, i32),
        (Encoding::Signed, 8) => store!(AtomicI64, i64),
        _ => Err("not assignable".into()),
    }
}

fn decode(bits: u64, encoding: Encoding, size: u64) -> Option<Scalar> {
    let shift = 64 - 8 * size.clamp(1, 8);
    Some(match (encoding, size) {
        (Encoding::Bool, _) => Scalar::Bool(bits != 0),
        (Encoding::Char, _) => Scalar::Str(char::from_u32(bits as u32)?.to_string()),
        (Encoding::Float, 4) => Scalar::Float(f64::from(f32::from_bits(bits as u32))),
        (Encoding::Float, _) => Scalar::Float(f64::from_bits(bits)),
        (Encoding::Signed, _) => Scalar::Int(i128::from((bits << shift) as i64 >> shift)),
        (Encoding::Unsigned, _) => Scalar::Int(i128::from(bits)),
        (Encoding::Other, _) => return None,
    })
}

/// The bits of a value for a type, and the value as the type holds it.
fn encode(value: &Scalar, encoding: Encoding, size: u64) -> Result<(u64, Scalar), String> {
    macro_rules! bits {
        ($kind:ty, $value:ident => $bits:expr) => {{
            let $value = <$kind>::from_scalar(value)?;
            Ok(($bits, $value.to_scalar()))
        }};
    }
    match (encoding, size) {
        (Encoding::Bool, 1) => bits!(bool, v => u64::from(v)),
        (Encoding::Float, 4) => bits!(f32, v => u64::from(v.to_bits())),
        (Encoding::Float, 8) => bits!(f64, v => v.to_bits()),
        (Encoding::Unsigned, 1) => bits!(u8, v => u64::from(v)),
        (Encoding::Unsigned, 2) => bits!(u16, v => u64::from(v)),
        (Encoding::Unsigned, 4) => bits!(u32, v => u64::from(v)),
        (Encoding::Unsigned, 8) => bits!(u64, v => v),
        (Encoding::Signed, 1) => bits!(i8, v => v as u64),
        (Encoding::Signed, 2) => bits!(i16, v => v as u64),
        (Encoding::Signed, 4) => bits!(i32, v => v as u64),
        (Encoding::Signed, 8) => bits!(i64, v => v as u64),
        (Encoding::Char, 4) => {
            let text = String::from_scalar(value)?;
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(only), None) => Ok((u64::from(u32::from(only)), Scalar::Str(text))),
                _ => Err(format!("{} is not one character", value.show())),
            }
        }
        _ => Err("not assignable".into()),
    }
}

/// `Mutex<Weights>` for `std::sync::poison::mutex::Mutex<app::Weights>`.
fn short_name(name: &str) -> String {
    static PATHS: OnceLock<Regex> = OnceLock::new();
    PATHS
        .get_or_init(|| Regex::new(r"(?:[\w{}#]+::)+|, (?:alloc::alloc::)?Global").expect("valid"))
        .replace_all(name, "")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use std::ops::AddAssign;
    use std::path::Path;
    use std::sync::{Arc, LazyLock};

    use super::*;
    use crate::debuginfo::NO_DEBUG_INFO;

    #[derive(Debug, Clone, Copy, PartialEq)]
    #[allow(dead_code)]
    enum Difficulty {
        Easy,
        Normal,
        Hard = 200,
    }

    #[derive(Debug)]
    #[allow(dead_code)]
    enum Shape {
        Empty,
        Circle(f64),
        Box { width: u8, height: i16 },
    }

    #[derive(Debug)]
    #[allow(dead_code)]
    struct Weights {
        padding: [u8; 200],
        common: f64,
        rare: f32,
        name: String,
        level: Difficulty,
        tags: Vec<f64>,
        maybe: Option<u32>,
        nothing: Option<Box<u8>>,
        boxed: Box<i16>,
        pair: (i32, bool),
        letter: char,
        shape: Shape,
        wait: Duration,
        shared: Arc<u64>,
        text: &'static str,
    }

    /// A container with unsafe code that trusts `length`.
    #[allow(dead_code)]
    struct Raw {
        start: *const u8,
        length: usize,
        used: AtomicU32,
    }
    unsafe impl Send for Raw {}

    #[repr(C)]
    #[allow(dead_code)]
    union Either {
        number: usize,
        text: &'static str,
    }

    #[repr(C, packed)]
    #[allow(dead_code)]
    struct Packed {
        flag: u8,
        number: u32,
        text: &'static str,
    }

    #[allow(dead_code)]
    struct Unusual {
        raw: Raw,
        either: Either,
        packed: Packed,
        level: f64,
    }

    #[used]
    static UNUSUAL: Mutex<Unusual> = Mutex::new(Unusual {
        raw: Raw {
            start: std::ptr::null(),
            length: 8,
            used: AtomicU32::new(2),
        },
        either: Either { number: 1 },
        packed: Packed {
            flag: 1,
            number: 5,
            text: "never read",
        },
        level: 0.5,
    });

    // Without #[used] an optimized build removes, or makes constant, a static that the
    // program never changes. The guide says the same.
    #[used]
    static ODDS: AtomicU32 = AtomicU32::new(60);
    #[used]
    static COLD: std::sync::atomic::AtomicI8 = std::sync::atomic::AtomicI8::new(-5);
    #[used]
    static FLAG: AtomicBool = AtomicBool::new(true);
    #[used]
    static SIMPLE: Mutex<f64> = Mutex::new(1.5);
    #[used]
    static BYTE: Mutex<u8> = Mutex::new(7);
    #[used]
    static TABLE: RwLock<Option<Weights>> = RwLock::new(None);
    #[used]
    static LAZY: LazyLock<RwLock<Weights>> = LazyLock::new(|| RwLock::new(weights()));
    #[used]
    static ONCE: OnceLock<Arc<Mutex<u16>>> = OnceLock::new();
    #[used]
    static NEVER: OnceLock<u32> = OnceLock::new();
    #[used]
    static POISONED: Mutex<u32> = Mutex::new(1);
    #[used]
    static BUSY: Mutex<u32> = Mutex::new(1);
    #[used]
    static PLAIN: u32 = 9;
    #[used]
    static mut RAW: u32 = 3;

    fn weights() -> Weights {
        Weights {
            padding: [0; 200],
            common: 1.0,
            rare: 2.5,
            name: "lazy".into(),
            level: Difficulty::Normal,
            tags: vec![0.5, 1.5],
            maybe: Some(3),
            nothing: None,
            boxed: Box::new(-4),
            pair: (1, true),
            letter: 'x',
            shape: Shape::Box {
                width: 2,
                height: -3,
            },
            wait: Duration::from_millis(5),
            shared: Arc::new(11),
            text: "fixed",
        }
    }

    /// The map of this test program. None: built without debug information.
    fn map() -> Option<&'static LiveMap> {
        static MAP: OnceLock<Option<LiveMap>> = OnceLock::new();
        // Keep every static in the program.
        let _ = ONCE.get_or_init(|| Arc::new(Mutex::new(3)));
        let _ = (
            LAZY.read().unwrap().common,
            NEVER.get(),
            std::hint::black_box(PLAIN),
        );
        let _ = (&TABLE, &POISONED, &BUSY, &COLD)
            .0
            .read()
            .map(|table| table.is_some());
        unsafe { RAW = std::hint::black_box(3) };
        MAP.get_or_init(|| {
            let started = Instant::now();
            match DebugInfo::of_this_program(Path::new(env!("CARGO_MANIFEST_DIR"))) {
                Ok(info) => {
                    println!("live map read in {:?}", started.elapsed());
                    Some(LiveMap::new(info))
                }
                Err(reason) if !cfg!(debug_assertions) => {
                    println!("live map: {reason}");
                    assert_eq!(reason, NO_DEBUG_INFO);
                    None
                }
                Err(reason) => panic!("{reason}"),
            }
        })
        .as_ref()
    }

    fn entry(path: &str) -> Entry {
        let path = format!("static:samantha::live::tests::{path}");
        let found = map().unwrap().look(4_000);
        let names: Vec<_> = found.iter().map(|entry| entry.path.clone()).collect();
        found
            .into_iter()
            .find(|entry| entry.path == path)
            .unwrap_or_else(|| panic!("{path} is not in {names:#?}"))
    }

    fn set(path: &str, value: Scalar) -> Result<Scalar, String> {
        let entry = entry(path);
        let result = map().unwrap().write(&entry.location, &value);
        assert!(entry.mutable || result.is_err(), "{path}");
        result
    }

    fn text(value: &str) -> Scalar {
        Scalar::Str(value.into())
    }

    #[test]
    fn atomics_are_found_and_set() {
        if map().is_none() {
            return;
        }
        let found = entry("ODDS");
        assert!(found.mutable && found.type_name.starts_with("Atomic"));
        assert_eq!(set("ODDS", Scalar::Int(195)), Ok(Scalar::Int(195)));
        assert_eq!(ODDS.load(Ordering::SeqCst), 195);
        assert_eq!(set("ODDS", Scalar::Int(-1)), Err("-1 is not a u32".into()));
        assert_eq!(set("COLD", Scalar::Int(-7)), Ok(Scalar::Int(-7)));
        assert_eq!(entry("COLD").preview, "-7");
        assert_eq!(set("FLAG", Scalar::Bool(false)), Ok(Scalar::Bool(false)));
        assert!(!FLAG.load(Ordering::SeqCst));
        assert!(set("FLAG", Scalar::Int(2)).is_err());
    }

    #[test]
    fn data_in_a_lock_is_read_and_set_through_its_type() {
        if map().is_none() {
            return;
        }
        assert_eq!(set("SIMPLE", Scalar::Int(2)), Ok(Scalar::Float(2.0)));
        assert_eq!(*SIMPLE.lock().unwrap(), 2.0);
        assert_eq!(set("BYTE", Scalar::Int(255)), Ok(Scalar::Int(255)));
        assert_eq!(*BYTE.lock().unwrap(), 255);
        assert_eq!(entry("TABLE").preview, "None");
        assert_eq!(entry("ONCE").preview, "3");
        assert_eq!(set("ONCE", Scalar::Int(4)), Ok(Scalar::Int(4)));
        assert_eq!(*ONCE.get().unwrap().lock().unwrap(), 4);
        assert_eq!(entry("NEVER").preview, "<not initialized yet>");

        let preview = |field: &str| entry(&format!("LAZY/{field}")).preview;
        assert!(entry("LAZY")
            .preview
            .starts_with("Weights { padding: [0, 0,"));
        assert_eq!(preview("maybe"), "Some(3)");
        assert_eq!(preview("nothing"), "None");
        assert_eq!(preview("tags"), "[0.5, 1.5]");
        assert_eq!(preview("pair"), "(1, true)");
        assert_eq!(preview("boxed"), "-4");
        assert_eq!(preview("shape"), "Box(Box { width: 2, height: -3 })");
        assert_eq!(preview("shared"), "11");
        assert_eq!(preview("text"), "'fixed'");
        assert_eq!(preview("wait"), "<Duration>");
        for (path, value) in [
            ("LAZY/common", Scalar::Float(4.25)),
            ("LAZY/rare", Scalar::Float(0.1)),
            ("LAZY/name", text("a much longer name than before")),
            ("LAZY/level", text("Hard")),
            ("LAZY/tags/[1]", Scalar::Int(9)),
            ("LAZY/maybe/Some", Scalar::Int(0)),
            ("LAZY/boxed", Scalar::Int(-300)),
            ("LAZY/pair/0", Scalar::Int(-2)),
            ("LAZY/letter", text("\u{e9}")),
            ("LAZY/shape/Box/height", Scalar::Int(-30)),
        ] {
            assert!(set(path, value).is_ok(), "{path}");
        }
        let held = LAZY.read().unwrap();
        assert_eq!((held.common, held.rare), (4.25, 0.1f32));
        assert_eq!(held.name, "a much longer name than before");
        assert_eq!((held.level, held.letter), (Difficulty::Hard, '\u{e9}'));
        assert_eq!(
            (held.tags[1], held.maybe, *held.boxed),
            (9.0, Some(0), -300)
        );
        assert_eq!((held.pair, *held.shared), ((-2, true), 11));
        assert!(matches!(
            held.shape,
            Shape::Box {
                width: 2,
                height: -30
            }
        ));
        drop(held);
        assert_eq!(
            set("LAZY/level", text("Brutal")),
            Err("'Brutal' is not one of Easy, Normal, Hard".into())
        );
        for (path, value) in [
            ("LAZY/letter", text("ab")),
            ("LAZY/pair/1", Scalar::Int(2)),
            ("LAZY/padding/[0]", Scalar::Int(256)),
        ] {
            assert!(set(path, value).is_err(), "{path}");
        }
        for path in ["LAZY", "LAZY/wait", "LAZY/shared", "LAZY/text", "LAZY/tags"] {
            assert!(!entry(path).mutable, "{path}");
            assert!(set(path, Scalar::Int(1)).is_err(), "{path}");
        }
    }

    #[test]
    fn a_static_without_a_lock_is_read_only() {
        if map().is_none() {
            return;
        }
        let found = entry("RAW");
        assert_eq!((found.preview.as_str(), found.mutable), ("3", false));
        assert_eq!(set("RAW", Scalar::Int(4)), Err("not assignable".into()));
    }

    #[test]
    fn a_held_or_poisoned_lock_is_reported() {
        if map().is_none() {
            return;
        }
        let found = entry("BUSY");
        let guard = BUSY.lock().unwrap();
        let started = Instant::now();
        assert_eq!(entry("BUSY").preview, "<locked by the program>");
        assert_eq!(
            map().unwrap().write(&found.location, &Scalar::Int(2)),
            Err(LOCKED.into())
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(guard);
        assert_eq!(set("BUSY", Scalar::Int(2)), Ok(Scalar::Int(2)));

        let _ = std::thread::spawn(|| {
            let _guard = POISONED.lock().unwrap();
            panic!("expected: poison the lock");
        })
        .join();
        let found = entry("POISONED");
        assert_eq!((found.preview.as_str(), found.mutable), ("1", false));
        assert!(set("POISONED", Scalar::Int(2))
            .unwrap_err()
            .contains("poisoned"));
    }

    /// The program holds a lock for a short time again and again, as in a round of work.
    #[test]
    fn a_lock_that_is_busy_for_a_moment_hides_nothing() {
        #[used]
        static OUTER: Mutex<(f64, Mutex<u32>)> = Mutex::new((1.0, Mutex::new(5)));
        if map().is_none() {
            return;
        }
        let path = "a_lock_that_is_busy_for_a_moment_hides_nothing::OUTER";
        let held = |work: &dyn Fn()| {
            std::thread::scope(|scope| {
                let (tell, told) = std::sync::mpsc::channel();
                scope.spawn(move || {
                    let _guard = OUTER.lock().unwrap();
                    tell.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                });
                told.recv().unwrap();
                work();
            });
        };
        held(&|| assert_eq!(entry(&format!("{path}/0")).preview, "1.0"));
        let inner = entry(&format!("{path}/1")).location;
        held(&|| {
            let result = map().unwrap().write(&inner, &Scalar::Int(6));
            assert_eq!(result, Ok(Scalar::Int(6)));
        });

        // The program takes the two locks in the other order: she lets go of the outer.
        let data = OUTER.lock().unwrap();
        let second: &'static Mutex<u32> = unsafe { &*std::ptr::from_ref(&data.1) };
        drop(data);
        std::thread::scope(|scope| {
            let guard = second.lock().unwrap();
            let write = scope.spawn(|| map().unwrap().write(&inner, &Scalar::Int(7)));
            std::thread::sleep(Duration::from_millis(50));
            let started = Instant::now();
            drop(OUTER.lock().unwrap());
            assert!(started.elapsed() < Duration::from_millis(200));
            drop(guard);
            assert_eq!(write.join().unwrap(), Ok(Scalar::Int(7)));
        });
    }

    #[test]
    fn unsafe_layouts_are_left_alone() {
        if map().is_none() {
            return;
        }
        let shown = |path: &str| {
            let found = entry(&format!("UNUSUAL/{path}"));
            (found.preview, found.mutable)
        };
        assert_eq!(shown("raw/length"), ("8".into(), false));
        assert_eq!(shown("raw/used"), ("2".into(), false));
        assert_eq!(shown("either"), ("<Either>".into(), false));
        assert_eq!(shown("packed/number"), ("5".into(), true));
        let path = "packed/text";
        assert_eq!(shown(path), ("<not aligned in memory>".into(), false));
        assert!(set(&format!("UNUSUAL/{path}"), text("other")).is_err());
        assert!(set("UNUSUAL/raw/length", Scalar::Int(9)).is_err());
        assert_eq!(set("UNUSUAL/level", Scalar::Int(1)), Ok(Scalar::Float(1.0)));
        assert_eq!(
            set("UNUSUAL/packed/number", Scalar::Int(7)),
            Ok(Scalar::Int(7))
        );
        let held = UNUSUAL.lock().unwrap();
        assert_eq!((held.raw.length, held.level), (8, 1.0));
        assert_eq!({ held.packed.number }, 7);
    }

    #[test]
    fn a_panic_under_a_lock_does_not_poison_it() {
        static SAFE: Mutex<u32> = Mutex::new(1);
        if map().is_none() {
            return;
        }
        SAFE.lock().unwrap().add_assign(1);
        let found = entry("a_panic_under_a_lock_does_not_poison_it::SAFE");
        let result = map().unwrap().at(&found.location, true, &mut |_| {
            panic!("expected: a bug in Samantha")
        });
        assert_eq!(result, Err("panicked: expected: a bug in Samantha".into()));
        assert_eq!(*SAFE.lock().unwrap(), 2);
    }

    #[test]
    fn names_are_short() {
        assert_eq!(
            short_name("std::sync::poison::mutex::Mutex<alloc::vec::Vec<app::{impl#0}::W, alloc::alloc::Global>>"),
            "Mutex<Vec<W>>"
        );
    }
}
