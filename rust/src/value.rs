//! Plain values that cross between the program and the model.

use serde_json::{json, Value};

use crate::metrics::number;

/// A plain value of a knob or of a place in the live map.
#[derive(Clone, Debug)]
pub enum Scalar {
    Bool(bool),
    Int(i128),
    Float(f64),
    Str(String),
}

impl PartialEq for Scalar {
    fn eq(&self, other: &Self) -> bool {
        use Scalar::*;
        match (self, other) {
            (Bool(a), Bool(b)) => a == b,
            (Str(a), Str(b)) => a == b,
            (Int(a), Int(b)) => a == b,
            _ => match (self.as_f64(), other.as_f64()) {
                // Two NaN are the same value here: a write of NaN did persist.
                (Some(a), Some(b)) => a == b || (a.is_nan() && b.is_nan()),
                _ => false,
            },
        }
    }
}

impl Scalar {
    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(value) => Some(Self::Bool(*value)),
            Value::String(value) => Some(Self::Str(value.clone())),
            Value::Number(value) => value
                .as_i64()
                .map(i128::from)
                .or_else(|| value.as_u64().map(i128::from))
                .map(Self::Int)
                .or_else(|| value.as_f64().map(Self::Float)),
            _ => None,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        match self {
            Self::Bool(value) => json!(value),
            Self::Str(value) => json!(value),
            Self::Float(value) => number(*value),
            Self::Int(value) => i64::try_from(*value)
                .map(|value| json!(value))
                .or_else(|_| u64::try_from(*value).map(|value| json!(value)))
                .unwrap_or_else(|_| json!(value.to_string())),
        }
    }

    /// The number, when this is one (a bool is not).
    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(value) => Some(*value as f64),
            Self::Float(value) => Some(*value),
            _ => None,
        }
    }

    /// As Python's `repr()` shows it, but with Rust's `true` and `false`.
    pub(crate) fn show(&self) -> String {
        match self {
            Self::Bool(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::Float(value) => format!("{value:?}"),
            Self::Str(value) => crate::util::repr(value),
        }
    }
}

/// A type that a knob can hold: the numbers, `bool`, and `String`.
pub trait KnobValue: Sized {
    #[doc(hidden)]
    const NAME: &'static str;
    #[doc(hidden)]
    fn to_scalar(&self) -> Scalar;
    #[doc(hidden)]
    fn from_scalar(value: &Scalar) -> Result<Self, String>;
}

macro_rules! integers {
    ($($kind:ty)*) => {$(
        impl KnobValue for $kind {
            const NAME: &'static str = stringify!($kind);
            fn to_scalar(&self) -> Scalar {
                Scalar::Int(*self as i128)
            }
            fn from_scalar(value: &Scalar) -> Result<Self, String> {
                let whole = match value {
                    Scalar::Int(value) => Some(*value),
                    // A model often writes 60.0 for 60. 2.5 is a mistake, not 2.
                    Scalar::Float(value) if value.fract() == 0.0 && value.abs() < 9e15 => {
                        Some(*value as i128)
                    }
                    _ => None,
                };
                whole
                    .and_then(|value| <$kind>::try_from(value).ok())
                    .ok_or_else(|| format!("{} is not a {}", value.show(), Self::NAME))
            }
        }
    )*};
}

integers!(u8 u16 u32 u64 usize i8 i16 i32 i64 isize);

macro_rules! floats {
    ($($kind:ty)*) => {$(
        impl KnobValue for $kind {
            const NAME: &'static str = stringify!($kind);
            fn to_scalar(&self) -> Scalar {
                Scalar::Float(f64::from(*self))
            }
            fn from_scalar(value: &Scalar) -> Result<Self, String> {
                value
                    .as_f64()
                    .map(|value| value as $kind)
                    .ok_or_else(|| format!("{} is not a number", value.show()))
            }
        }
    )*};
}

floats!(f32 f64);

impl KnobValue for bool {
    const NAME: &'static str = "bool";
    fn to_scalar(&self) -> Scalar {
        Scalar::Bool(*self)
    }
    fn from_scalar(value: &Scalar) -> Result<Self, String> {
        match value {
            Scalar::Bool(value) => Ok(*value),
            _ => Err(format!("{} is not a bool", value.show())),
        }
    }
}

impl KnobValue for String {
    const NAME: &'static str = "String";
    fn to_scalar(&self) -> Scalar {
        Scalar::Str(self.clone())
    }
    fn from_scalar(value: &Scalar) -> Result<Self, String> {
        match value {
            Scalar::Str(value) => Ok(value.clone()),
            _ => Err(format!("{} is not a string", value.show())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_refuse_what_does_not_fit() {
        assert_eq!(u32::from_scalar(&Scalar::Float(60.0)), Ok(60));
        assert_eq!(
            u32::from_scalar(&Scalar::Float(2.5)),
            Err("2.5 is not a u32".into())
        );
        assert_eq!(
            u8::from_scalar(&Scalar::Int(256)),
            Err("256 is not a u8".into())
        );
        assert_eq!(
            u8::from_scalar(&Scalar::Int(-1)),
            Err("-1 is not a u8".into())
        );
        assert_eq!(f64::from_scalar(&Scalar::Int(3)), Ok(3.0));
        assert!(f64::from_scalar(&Scalar::Bool(true)).is_err());
        assert!(bool::from_scalar(&Scalar::Int(1)).is_err());
        assert_eq!(
            Scalar::from_json(&json!(u64::MAX)),
            Some(Scalar::Int(u64::MAX.into()))
        );
        assert_eq!(Scalar::from_json(&json!(null)), None);
        assert_eq!(Scalar::Int(3), Scalar::Float(3.0));
        assert_eq!(Scalar::Float(f64::NAN).to_json(), json!("NaN"));
    }
}
