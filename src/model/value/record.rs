use std::fmt::Display;

use lasso::Rodeo;

use crate::model::eval::{Lookup, RecordId, Resolved, ResolvedRef};
use crate::model::value::display::WithDisplayCtxExt as _;
use crate::model::value::DisplayWith;
use crate::nodehasher::{HashNode, NodeHasher};

use super::super::parameters::{Parameters, Patterns};
use super::Ident;
use super::Value;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Record schema {0} is already declared")]
    DuplicateRecordSchema(String),
}

#[derive(Debug, Default, Clone)]
pub struct RecordSchema {
    pub name: Ident,
    pub fields: Parameters,
}

impl HashNode for RecordSchema {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("record_schema");
        h.append_to_hash(self.name);
        h.append_to_hash(&self.fields);
    }
}

#[derive(Debug, Default, Clone)]
pub struct RecordSchemas(Vec<RecordSchema>);

impl RecordSchemas {
    pub fn register(
        &mut self,
        interner: &mut Rodeo,
        name: &str,
        fields: Parameters,
    ) -> Result<RecordId, Error> {
        let ident = Ident(interner.get_or_intern(name));
        if let Some(_) = self.0.iter().find(|r| r.name == ident) {
            return Err(Error::DuplicateRecordSchema(String::from(name)));
        }
        self.0.push(RecordSchema {
            name: ident,
            fields,
        });

        Ok(RecordId(self.0.len() - 1))
    }

    pub fn find(&self, name: Ident) -> Option<(RecordId, &RecordSchema)> {
        self.0.iter().enumerate().find_map(|(ix, r)| {
            if r.name == name {
                Some((RecordId(ix), r))
            } else {
                None
            }
        })
    }
}

impl std::ops::Index<RecordId> for RecordSchemas {
    type Output = RecordSchema;

    fn index(&self, index: RecordId) -> &Self::Output {
        &self.0[index.0]
    }
}

#[derive(Debug, Default)]
pub struct RecordPattern {
    pub schema: RecordId,
    pub patterns: Patterns,
}

impl DisplayWith for RecordPattern {
    fn fmt<'a>(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        resolved: ResolvedRef<'a>,
    ) -> std::fmt::Result {
        let record = resolved.get(self.schema);
        record.name.fmt(f, resolved);
        write!(f, "(");
        let mut iter = record.fields.0.iter().zip(self.patterns.0.iter());
        if let Some(((param, _), (pat))) = iter.next() {
            param.fmt(f, resolved)?;
            write!(f, " = ")?;
            pat.fmt(f, resolved)?;
        }
        for ((param, _), (pat)) in iter {
            write!(f, ", ")?;
            param.fmt(f, resolved)?;
            write!(f, " = ")?;
            pat.fmt(f, resolved)?;
        }
        write!(f, ")")?;
        Ok(())
    }
}

impl RecordPattern {
    pub fn matches(&self, record: &Record) -> bool {
        self.schema == record.schema && self.patterns.matches(&record.values)
    }
}

impl HashNode for RecordPattern {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("record_pattern");
        h.append_to_hash(h.ctx.get(self.schema));
        h.append_to_hash(&self.patterns.0);
    }
}

#[derive(Debug, Clone)]
pub struct Record {
    pub schema: RecordId,
    pub values: Vec<Value>,
}

impl HashNode for Record {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("record");
        h.append_to_hash(&h.ctx.get(self.schema));
        h.append_to_hash(&self.values);
    }
}

impl DisplayWith for Record {
    fn fmt<'a>(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        resolved: ResolvedRef<'a>,
    ) -> std::fmt::Result {
        let schema = resolved.get(self.schema);
        schema.name.with_ctx(resolved).fmt(f)?;
        write!(f, "(")?;
        let mut it = schema.fields.0.iter().zip(self.values.iter());
        if let Some(((name, _param), value)) = it.next() {
            write!(
                f,
                "{}={}",
                name.with_ctx(resolved),
                value.with_ctx(resolved)
            )?;

            for ((name, param), value) in it {
                write!(
                    f,
                    ", {}={}",
                    name.with_ctx(resolved),
                    value.with_ctx(resolved)
                )?;
            }
            write!(f, ")")?;
        }
        Ok(())
    }
}

impl<'a> PartialEq for Record {
    fn eq(&self, other: &Self) -> bool {
        self.schema == other.schema && self.values == other.values
    }
}

impl<'a> Eq for Record {}

// impl<'a> PartialOrd for Record {
//     fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
//         Some(self.cmp(other))
//     }
// }

// impl<'a> Ord for Record {
//     fn cmp(&self, other: &Self) -> std::cmp::Ordering {
//         match self.schema.name.cmp(&other.schema.name) {
//             core::cmp::Ordering::Equal => {}
//             ord => return ord,
//         }
//         self.values.cmp(&other.values)
//     }
// }

impl<'a> std::hash::Hash for Record {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.schema.0.hash(state);
        self.values.hash(state);
    }
}

impl<'a> Default for Record {
    fn default() -> Self {
        Self {
            schema: Default::default(),
            values: Default::default(),
        }
    }
}
