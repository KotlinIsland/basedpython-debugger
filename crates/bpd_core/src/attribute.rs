//! attribute breakpoints: an attribute that is used, rather than a line that is
//! run
//!
//! a [`crate::SourceBreakpoint`] with an [`access`] is set on the line that
//! **declares** an attribute — `b = 1` in a class body, a dataclass's `c: int`,
//! `self.e = …` in a method — and stops a thread that is about to read, write
//! or delete that attribute on the class, a subclass, or an instance of either
//!
//! the line is only how the attribute is named. nothing is stopped at the line
//! itself, and it does not have to run again
//!
//! it is a different thing from a [data breakpoint](crate::watch). that watches
//! one dict's key from a stopped program and sees writes only, whoever makes
//! them; this names the attribute of **every** instance, before any exists, and
//! sees reads too — but only the ones python code makes with `value.name`
//!
//! [`access`]: crate::SourceBreakpoint::access

use crate::value::Value;

/// one use of a watched attribute, about to happen
///
/// the thread is held **before** the access runs, so everything here is what
/// was true just before it
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Accessed {
    /// what the program is about to do to it
    pub kind: AccessKind,
    /// the attribute, as the interpreter names it — `__x` in a class `A` is
    /// `_A__x`
    pub name: String,
    /// the object it is used on
    pub owner: Owner,
    /// what the name holds now, before the access
    pub found: Found,
    /// what a write is about to store, and `None` for a read or a delete
    pub storing: Option<Box<Value>>,
}

/// what the program does to an attribute
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessKind {
    /// `value.name`, and the first half of `value.name += 1`
    Read,
    /// `value.name = …`
    Write,
    /// `del value.name`
    Delete,
}

/// the object an attribute is used on
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "on", rename_all = "snake_case")]
pub enum Owner {
    /// an instance of this class
    Instance {
        /// the class, qualified by its module
        class: String,
    },
    /// this class itself
    Class {
        /// the class, qualified by its module
        class: String,
    },
}

/// where an attribute's value is, the way python looks one up
///
/// read off the objects' own storage, running none of the program's code. so
/// where the program's code is what decides, that is what is said, and no value
/// is given: finding out would be running it a second time
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "found", rename_all = "snake_case")]
pub enum Found {
    /// the instance itself holds it
    Instance {
        /// what it holds
        value: Box<Value>,
    },
    /// a class holds it
    Class {
        /// the class whose own namespace it is in
        class: String,
        /// what it holds
        value: Box<Value>,
    },
    /// a class holds a descriptor under the name — a property, a method — and
    /// the descriptor decides what the access does
    Descriptor {
        /// the class whose own namespace it is in
        class: String,
        /// the descriptor's type
        kind: String,
    },
    /// a class looks every attribute up its own way
    Overridden {
        /// the class that defines `__getattribute__`
        class: String,
    },
    /// nothing holds it, so a read of it asks `__getattr__` if there is one and
    /// raises `AttributeError` if there is not
    Absent,
}

impl std::fmt::Display for AccessKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Read => "read",
            Self::Write => "written",
            Self::Delete => "deleted",
        })
    }
}

impl std::fmt::Display for Owner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instance { class } => write!(formatter, "an instance of `{class}`"),
            Self::Class { class } => write!(formatter, "the class `{class}`"),
        }
    }
}

impl std::fmt::Display for Found {
    /// where, and not what: a value is rendered by whoever shows it
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instance { .. } => formatter.write_str("held by the instance"),
            Self::Class { class, .. } => write!(formatter, "held by the class `{class}`"),
            Self::Descriptor { class, kind } => {
                write!(formatter, "decided by a `{kind}` of the class `{class}`")
            }
            Self::Overridden { class } => {
                write!(formatter, "decided by `{class}.__getattribute__`")
            }
            Self::Absent => formatter.write_str("not held by anything yet"),
        }
    }
}

impl Found {
    /// what is held, when it can be known without running the program's code
    #[must_use]
    pub fn value(&self) -> Option<&Value> {
        match self {
            Self::Instance { value } | Self::Class { value, .. } => Some(value),
            Self::Descriptor { .. } | Self::Overridden { .. } | Self::Absent => None,
        }
    }
}

impl std::fmt::Display for Accessed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "`{}` is about to be {} on {}, and is {}",
            self.name, self.kind, self.owner, self.found
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_access_says_what_is_about_to_happen_and_where_the_value_is() {
        let accessed = Accessed {
            kind: AccessKind::Write,
            name: "b".to_string(),
            owner: Owner::Instance {
                class: "S".to_string(),
            },
            found: Found::Descriptor {
                class: "A".to_string(),
                kind: "property".to_string(),
            },
            storing: None,
        };
        assert_eq!(
            accessed.to_string(),
            "`b` is about to be written on an instance of `S`, and is decided by a \
             `property` of the class `A`"
        );
        assert_eq!(accessed.found.value(), None);
    }
}
