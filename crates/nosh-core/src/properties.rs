//! Decoding D-Bus `a{sv}` property maps without intermediate variants.
//!
//! zbus' dynamic `OwnedVariant` stores every byte of a byte array as one
//! `Variant::U8`, so decoding an icon pixmap or a notification image through it
//! allocates tens of times the payload size. These helpers read the variant's
//! signature and deserialize its value directly into the wanted type, and skip
//! values that have the wrong type without allocating them.

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, SeqAccess, Visitor};
use zbus::{OwnedVariant, Signature, Type, Variant};

pub(crate) struct PropertyValue<T>(pub(crate) Option<T>);

impl<'de, T> Deserialize<'de> for PropertyValue<T>
where
    T: Deserialize<'de> + Type,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PropertyVisitor<T>(PhantomData<T>);

        impl<'de, T> Visitor<'de> for PropertyVisitor<T>
        where
            T: Deserialize<'de> + Type,
        {
            type Value = PropertyValue<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a D-Bus property variant")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let signature: Signature = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                if &signature != T::SIGNATURE {
                    let _: IgnoredAny = seq
                        .next_element()?
                        .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                    return Ok(PropertyValue(None));
                }
                let value = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                Ok(PropertyValue(Some(value)))
            }
        }

        deserializer.deserialize_any(PropertyVisitor(PhantomData))
    }
}

pub(crate) struct SmallProperty(pub(crate) Option<OwnedVariant>);

impl<'de> Deserialize<'de> for SmallProperty {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SmallVisitor;

        impl<'de> Visitor<'de> for SmallVisitor {
            type Value = SmallProperty;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a D-Bus property variant")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let signature: Signature = next(&mut seq, &self, 0)?;
                let value = match signature {
                    Signature::U8 => Some(OwnedVariant::from(next::<u8, _>(&mut seq, &self, 1)?)),
                    Signature::Bool => {
                        Some(OwnedVariant::from(next::<bool, _>(&mut seq, &self, 1)?))
                    }
                    Signature::I16 => Some(OwnedVariant::from(next::<i16, _>(&mut seq, &self, 1)?)),
                    Signature::U16 => Some(OwnedVariant::from(next::<u16, _>(&mut seq, &self, 1)?)),
                    Signature::I32 => Some(OwnedVariant::from(next::<i32, _>(&mut seq, &self, 1)?)),
                    Signature::U32 => Some(OwnedVariant::from(next::<u32, _>(&mut seq, &self, 1)?)),
                    Signature::I64 => Some(OwnedVariant::from(next::<i64, _>(&mut seq, &self, 1)?)),
                    Signature::U64 => Some(OwnedVariant::from(next::<u64, _>(&mut seq, &self, 1)?)),
                    Signature::F64 => Some(OwnedVariant::from(next::<f64, _>(&mut seq, &self, 1)?)),
                    Signature::Str => {
                        let value: String = next(&mut seq, &self, 1)?;
                        OwnedVariant::try_from(Variant::from(value)).ok()
                    }
                    _ => {
                        let _: IgnoredAny = next(&mut seq, &self, 1)?;
                        None
                    }
                };
                Ok(SmallProperty(value))
            }
        }

        deserializer.deserialize_any(SmallVisitor)
    }
}

fn next<'de, T, A>(seq: &mut A, expected: &dyn de::Expected, index: usize) -> Result<T, A::Error>
where
    T: Deserialize<'de>,
    A: SeqAccess<'de>,
{
    seq.next_element()?
        .ok_or_else(|| de::Error::invalid_length(index, expected))
}
