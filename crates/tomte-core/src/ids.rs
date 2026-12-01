//! Identifiers and small value types shared by the state machines.
//!
//! Every value is constructed by the caller and passed in; nothing here reads
//! ambient state.

use core::fmt;

pub use crate::record::InvalidId;

// Persistence must go through the same parser as live input.
macro_rules! text_serde {
    ($ty:ident, $parse:expr) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let text = <String as serde::Deserialize>::deserialize(d)?;
                $parse(&text)
                    .map_err(|_| serde::de::Error::custom(concat!("invalid ", stringify!($ty))))
            }
        }
    };
}

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Accepts an identifier (`record::check_identifier`): one line,
            /// at most `record::ID_MAX` bytes, no whitespace, no secret.
            pub fn new(value: impl Into<String>) -> Result<Self, InvalidId> {
                let value = value.into();
                crate::record::check_identifier(&value)?;
                Ok(Self(value))
            }

            /// The identifier text.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(
    /// Stable identifier of one journaled external intent.
    OpId
);
string_id!(
    /// Identifier of one registered Launch.
    LaunchId
);
string_id!(
    /// Identifier of one Attempt.
    AttemptId
);
string_id!(
    /// A fully qualified Git ref name, such as `refs/tomte/tasks/tm-01`.
    RefName
);
string_id!(
    /// A branch name on a remote or forge.
    BranchName
);
string_id!(
    /// A remote URL or name the broker pushes to.
    Remote
);
string_id!(
    /// A forge repository, such as `owner/name`.
    Repo
);

/// A Git object id: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits, never
/// all zeros. Git reads the all-zero id as "delete the ref"; Tomte deletes
/// only through a `Tombstone` operation (ADR-0001 §2), so ref absence is
/// [`RefValue::Absent`] and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid(String);

/// The text passed to [`Oid::parse`] is not a usable object id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidOid {
    /// Not 40 or 64 lowercase hex digits.
    Malformed,
    /// The all-zero deletion sentinel.
    ZeroSentinel,
}

impl Oid {
    /// Parses a lowercase hex object id of SHA-1 or SHA-256 length, refusing
    /// the all-zero sentinel.
    pub fn parse(hex: &str) -> Result<Self, InvalidOid> {
        let length_ok = hex.len() == 40 || hex.len() == 64;
        let digits_ok = hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !(length_ok && digits_ok) {
            Err(InvalidOid::Malformed)
        } else if hex.bytes().all(|b| b == b'0') {
            Err(InvalidOid::ZeroSentinel)
        } else {
            Ok(Self(hex.to_owned()))
        }
    }

    /// The hex text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

text_serde!(Oid, Oid::parse);
string_id!(TaskId);
text_serde!(TaskId, TaskId::new);
text_serde!(LaunchId, LaunchId::new);
text_serde!(Repo, Repo::new);
string_id!(HostId);
string_id!(CauseKey);
string_id!(BootId);

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The value of a ref at one observation: absent, or pointing at an object.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RefValue {
    /// The ref does not exist.
    Absent,
    /// The ref points at this object.
    At(Oid),
}

impl fmt::Display for RefValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => f.write_str("absent"),
            Self::At(oid) => oid.fmt(f),
        }
    }
}

/// The immutable fencing generation of one Launch (ADR-0002 §4).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Generation(pub u64);

impl fmt::Display for Generation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "g{}", self.0)
    }
}

/// A reconcile probe's sequence number, strictly increasing per intent and
/// assigned by `tomted`. The first probe is `ProbeSeq(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProbeSeq(pub u64);

/// A forge pull request number.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct PrNumber(pub u64);

impl fmt::Display for PrNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// An observation time in milliseconds since the Unix epoch, read by `tomted`
/// and passed in. The core never reads a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObservedAt(pub u64);

/// A non-blank owner rationale, required for every manual settlement. It is
/// journaled, so it is structured text (`record::check_structured_text`):
/// short, and free of terminal escapes, diffs and secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rationale(String);

/// Why [`Rationale::new`] refused its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidRationale {
    /// Empty or only whitespace.
    Blank,
    /// Raw content that may not enter a structured record.
    Raw(crate::record::RawContent),
}

impl Rationale {
    /// Accepts owner text that is not blank and is structured text.
    pub fn new(text: impl Into<String>) -> Result<Self, InvalidRationale> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(InvalidRationale::Blank);
        }
        crate::record::check_structured_text(&text).map_err(InvalidRationale::Raw)?;
        Ok(Self(text))
    }

    /// The rationale text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether the local subprocess or request behind an external mutation is
/// known to have stopped. Negative observations settle nothing without it
/// (ADR-0001 §4, `IntentJournal.tla` quiescence guard).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quiescence {
    /// The subprocess or scope is confirmed exited.
    Confirmed,
    /// The subprocess may still be running.
    NotConfirmed,
}
