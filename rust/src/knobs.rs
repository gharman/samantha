//! What the program declares: knobs (`expose`) and functions (`action`).

use std::sync::atomic::{
    AtomicBool, AtomicI16, AtomicI32, AtomicI64, AtomicI8, AtomicIsize, AtomicU16, AtomicU32,
    AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use crate::util::{guarded, lock};
use crate::value::{KnobValue, Scalar};

/// The limits of a knob: `(low, high)`, `low..=high`, or `..` for none.
#[derive(Clone, Debug)]
pub struct Bounds<T>(Option<(T, T)>);

impl<T> From<(T, T)> for Bounds<T> {
    fn from(bounds: (T, T)) -> Self {
        Self(Some(bounds))
    }
}

impl<T> From<std::ops::RangeInclusive<T>> for Bounds<T> {
    fn from(range: std::ops::RangeInclusive<T>) -> Self {
        Self(Some(range.into_inner()))
    }
}

impl<T> From<std::ops::RangeFull> for Bounds<T> {
    fn from(_: std::ops::RangeFull) -> Self {
        Self(None)
    }
}

/// Something that `expose` can read and set: an atomic, in a `static` or in an `Arc`.
pub trait Knob: Send + Sync + 'static {
    type Value: KnobValue;
    #[doc(hidden)]
    fn load(&self) -> Self::Value;
    #[doc(hidden)]
    fn store(&self, value: Self::Value);
}

macro_rules! atomics {
    ($($atomic:ty => $value:ty,)*) => {$(
        atomics!(@one &'static $atomic, $value);
        atomics!(@one Arc<$atomic>, $value);
    )*};
    (@one $knob:ty, $value:ty) => {
        impl Knob for $knob {
            type Value = $value;
            fn load(&self) -> $value {
                (**self).load(Ordering::SeqCst)
            }
            fn store(&self, value: $value) {
                (**self).store(value, Ordering::SeqCst)
            }
        }
    };
}

atomics! {
    AtomicBool => bool,
    AtomicU8 => u8, AtomicU16 => u16, AtomicU32 => u32, AtomicU64 => u64, AtomicUsize => usize,
    AtomicI8 => i8, AtomicI16 => i16, AtomicI32 => i32, AtomicI64 => i64, AtomicIsize => isize,
}

type Getter = Box<dyn Fn() -> Scalar + Send + Sync>;
type Setter = Box<dyn Fn(&Scalar) -> Result<(), String> + Send + Sync>;

/// A knob that the program declared.
pub(crate) struct Exposure {
    pub name: String,
    pub type_name: &'static str,
    pub bounds: Option<(Scalar, Scalar)>,
    /// The value when the knob was declared. Slack lines move a knob back toward it,
    /// never past it.
    pub start: Option<Scalar>,
    getter: Getter,
    setter: Setter,
    convert: fn(&Scalar) -> Result<Scalar, String>,
}

impl Exposure {
    pub(crate) fn new<T: KnobValue>(
        name: &str,
        get: impl Fn() -> T + Send + Sync + 'static,
        set: impl Fn(T) + Send + Sync + 'static,
        bounds: Bounds<T>,
    ) -> Self {
        let mut exposure = Self {
            name: name.to_string(),
            type_name: T::NAME,
            bounds: bounds
                .0
                .map(|(low, high)| (low.to_scalar(), high.to_scalar())),
            start: None,
            getter: Box::new(move || get().to_scalar()),
            setter: Box::new(move |value| {
                set(T::from_scalar(value)?);
                Ok(())
            }),
            convert: |value| T::from_scalar(value).map(|value| value.to_scalar()),
        };
        exposure.start = exposure.get().ok();
        exposure
    }

    pub(crate) fn of<K: Knob>(name: &str, knob: K, bounds: Bounds<K::Value>) -> Self {
        let knob = Arc::new(knob);
        let target = knob.clone();
        Self::new(name, move || knob.load(), move |v| target.store(v), bounds)
    }

    /// The current value. The program's code can panic; that must not end a turn.
    pub(crate) fn get(&self) -> Result<Scalar, String> {
        guarded(|| (self.getter)())
    }

    /// Check the type and the bounds, then set. Returns the value as the type holds it.
    pub(crate) fn set(&self, value: &Scalar) -> Result<Scalar, String> {
        let value = (self.convert)(value)?;
        if !self.within(&value) {
            return Err(format!(
                "{} is outside declared bounds {}",
                value.show(),
                self.show_bounds()
            ));
        }
        guarded(|| (self.setter)(&value))??;
        Ok(value)
    }

    pub(crate) fn within(&self, value: &Scalar) -> bool {
        match &self.bounds {
            None => true,
            Some((low, high)) => match (low.as_f64(), value.as_f64(), high.as_f64()) {
                (Some(low), Some(value), Some(high)) => (low..=high).contains(&value),
                _ => true, // bounds on text or a bool mean nothing
            },
        }
    }

    pub(crate) fn show_bounds(&self) -> String {
        match &self.bounds {
            Some((low, high)) => format!("({}, {})", low.show(), high.show()),
            None => "none".into(),
        }
    }

    pub(crate) fn bounds_json(&self) -> Value {
        match &self.bounds {
            Some((low, high)) => json!([low.to_json(), high.to_json()]),
            None => Value::Null,
        }
    }

    pub(crate) fn start_json(&self) -> Value {
        self.start.as_ref().map(Scalar::to_json).unwrap_or_default()
    }

    /// (current value, starting value) when both are numbers.
    pub(crate) fn numbers(&self) -> Option<(f64, f64)> {
        Some((self.get().ok()?.as_f64()?, self.start.as_ref()?.as_f64()?))
    }
}

/// The arguments of one call of an [`action`](crate::action).
#[derive(Clone, Debug, Default)]
pub struct Args {
    pub positional: Vec<Value>,
    pub named: Map<String, Value>,
}

impl Args {
    /// An argument by its name, or by its position when it has no name in the call.
    pub fn get(&self, position: usize, name: &str) -> Option<&Value> {
        self.named
            .get(name)
            .or_else(|| self.positional.get(position))
    }
}

type Function = Box<dyn Fn(&Args) -> Result<Value, String> + Send + Sync>;

/// A function that the program registered.
pub(crate) struct Action {
    pub name: String,
    pub description: String,
    pub function: Function,
}

impl Action {
    pub(crate) fn call(&self, args: &Args) -> Result<Value, String> {
        guarded(|| (self.function)(args))?
    }
}

/// The declared knobs and functions, in the order of their declaration.
#[derive(Default)]
pub(crate) struct Registry {
    knobs: Mutex<Vec<Arc<Exposure>>>,
    actions: Mutex<Vec<Arc<Action>>>,
}

impl Registry {
    pub(crate) fn expose(&self, exposure: Exposure) {
        replace(&self.knobs, exposure, |a, b| a.name == b.name);
    }

    pub(crate) fn register(&self, action: Action) {
        replace(&self.actions, action, |a, b| a.name == b.name);
    }

    pub(crate) fn knobs(&self) -> Vec<Arc<Exposure>> {
        lock(&self.knobs).clone()
    }

    pub(crate) fn actions(&self) -> Vec<Arc<Action>> {
        lock(&self.actions).clone()
    }

    /// The knob of a path `exposed:<name>`.
    pub(crate) fn knob(&self, path: &str) -> Option<Arc<Exposure>> {
        let name = path.strip_prefix("exposed:")?;
        let knobs = lock(&self.knobs);
        knobs.iter().find(|knob| knob.name == name).cloned()
    }
}

fn replace<T>(items: &Mutex<Vec<Arc<T>>>, item: T, same: impl Fn(&T, &T) -> bool) {
    let mut items = lock(items);
    let item = Arc::new(item);
    match items.iter_mut().find(|known| same(known, &item)) {
        Some(known) => *known = item,
        None => items.push(item),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_knob_checks_type_and_bounds_and_keeps_its_start() {
        static ODDS: AtomicU32 = AtomicU32::new(60);
        let knob = Exposure::of("odds", &ODDS, (22, 600).into());
        assert_eq!(knob.set(&Scalar::Float(195.0)), Ok(Scalar::Int(195)));
        assert_eq!(ODDS.load(Ordering::SeqCst), 195);
        assert_eq!(
            knob.set(&Scalar::Int(601)),
            Err("601 is outside declared bounds (22, 600)".into())
        );
        assert_eq!(
            knob.set(&Scalar::Float(60.5)),
            Err("60.5 is not a u32".into())
        );
        assert_eq!(ODDS.load(Ordering::SeqCst), 195);
        assert_eq!(knob.start, Some(Scalar::Int(60)));
        assert_eq!(knob.numbers(), Some((195.0, 60.0)));
        assert_eq!(knob.bounds_json(), json!([22, 600]));
    }

    #[test]
    fn a_knob_that_panics_is_an_error() {
        let knob = Exposure::new("bad", || -> f64 { panic!("gone") }, |_| (), (..).into());
        assert_eq!(knob.get(), Err("panicked: gone".into()));
        assert_eq!(knob.start, None);
    }

    #[test]
    fn a_second_declaration_replaces_the_first() {
        let registry = Registry::default();
        registry.expose(Exposure::new("a", || 1, |_: i32| (), (..).into()));
        registry.expose(Exposure::new("b", || 2, |_: i32| (), (..).into()));
        registry.expose(Exposure::new("a", || 3, |_: i32| (), (..).into()));
        let values: Vec<_> = registry.knobs().iter().map(|knob| knob.get()).collect();
        assert_eq!(values, [Ok(Scalar::Int(3)), Ok(Scalar::Int(2))]);
        assert!(registry.knob("exposed:b").is_some() && registry.knob("b").is_none());
    }
}
