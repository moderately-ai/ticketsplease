//! Optional project vocabulary. All extension data lives in one managed `tkt:`
//! mapping; unrelated YAML and the Markdown body are never reserialized.
use crate::{
    config::Config,
    error::{Error, Result},
    store::validate_slug,
    Ticket,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::Yaml;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Schema {
    pub fields: BTreeMap<String, Field>,
    pub kinds: BTreeMap<String, Kind>,
    pub backlogs: BTreeMap<String, Backlog>,
    pub relations: BTreeMap<String, Relation>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    #[serde(rename = "type")]
    pub ty: FieldType,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub required_in: Vec<String>,
    #[serde(default)]
    pub kinds: Vec<String>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    String,
    Number,
    Integer,
    Boolean,
    Enum,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Kind {
    pub backlog: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backlog {
    #[serde(default = "yes")]
    pub dispatch: bool,
}
fn yes() -> bool {
    true
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    pub target: Target,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Ticket,
    File,
    Record,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Work {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Preserve an implicit ordering key when a ticket is renamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank_seed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backlog: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub moves: Vec<Move>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Move {
    pub position: String,
    pub by: String,
    pub reason: String,
    pub at: u64,
    pub backlog: String,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub relation: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

fn json(y: &Yaml) -> Result<Value> {
    Ok(match y {
        Yaml::Hash(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    Ok((
                        k.as_str()
                            .ok_or_else(|| Error::Invalid("tkt mapping needs string keys".into()))?
                            .to_owned(),
                        json(v)?,
                    ))
                })
                .collect::<Result<_>>()?,
        ),
        Yaml::Array(a) => Value::Array(a.iter().map(json).collect::<Result<_>>()?),
        Yaml::Boolean(v) => Value::Bool(*v),
        Yaml::Integer(v) => (*v).into(),
        Yaml::String(s) => Value::String(s.clone()),
        Yaml::Real(s) => {
            serde_json::from_str(s).map_err(|_| Error::Invalid("invalid numeric field".into()))?
        }
        _ => return Err(Error::Invalid("invalid value in tkt mapping".into())),
    })
}
impl Work {
    pub fn parse(y: &Yaml) -> Result<Self> {
        if y.is_badvalue() {
            return Ok(Self::default());
        }
        serde_json::from_value(json(y)?)
            .map_err(|e| Error::Invalid(format!("invalid tkt metadata: {e}")))
    }
    pub fn position(&self) -> Option<&str> {
        self.moves
            .last()
            .filter(|m| Some(&m.backlog) == self.backlog.as_ref())
            .map(|m| m.position.as_str())
    }
}
impl Field {
    fn valid(&self, v: &Value) -> bool {
        match self.ty {
            FieldType::String => v.is_string(),
            FieldType::Boolean => v.is_boolean(),
            FieldType::Integer => v.is_i64(),
            FieldType::Number => v.is_number() && (!v.is_u64() || v.is_i64()),
            FieldType::Enum => v
                .as_str()
                .is_some_and(|s| self.values.iter().any(|item| item == s)),
        }
    }
    pub fn parse(&self, raw: &str) -> Result<Value> {
        let value = match self.ty {
            FieldType::String | FieldType::Enum => Value::String(raw.to_owned()),
            _ => serde_json::from_str(raw)
                .map_err(|_| Error::Invalid(format!("expected {:?}, got {raw}", self.ty)))?,
        };
        if !self.valid(&value) {
            return Err(Error::Invalid(format!(
                "invalid {:?} value: {raw}",
                self.ty
            )));
        }
        Ok(value)
    }
}
impl Schema {
    pub fn validate(&self, config: &Config) -> Result<()> {
        for name in self
            .backlogs
            .keys()
            .chain(self.kinds.keys())
            .chain(self.relations.keys())
            .chain(self.fields.keys())
        {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            {
                return Err(Error::Invalid(format!("invalid project key `{name}`")));
            }
        }
        if self.relations.contains_key("related") || self.relations.contains_key("depends-on") {
            return Err(Error::Invalid(
                "related and depends-on are reserved relation names".into(),
            ));
        }
        let states = config.state_registry();
        for (name, kind) in &self.kinds {
            if let Some(b) = &kind.backlog {
                if !self.backlogs.contains_key(b) {
                    return Err(Error::Invalid(format!(
                        "kind `{name}`: unknown backlog `{b}`"
                    )));
                }
            }
        }
        for (name, f) in &self.fields {
            if (f.ty == FieldType::Enum) == f.values.is_empty()
                || f.values.iter().collect::<BTreeSet<_>>().len() != f.values.len()
                || f.values.iter().any(|v| v.trim().is_empty())
            {
                return Err(Error::Invalid(format!(
                    "field `{name}`: only enums take values and require distinct nonempty options"
                )));
            }
            for state in &f.required_in {
                if !states.contains(state) {
                    return Err(Error::Invalid(format!(
                        "field `{name}`: unknown state `{state}`"
                    )));
                }
            }
            for k in &f.kinds {
                if !self.kinds.contains_key(k) {
                    return Err(Error::Invalid(format!(
                        "field `{name}`: unknown kind `{k}`"
                    )));
                }
            }
        }
        Ok(())
    }
    pub fn field(&self, key: &str) -> Result<&Field> {
        self.fields
            .get(key)
            .ok_or_else(|| Error::Invalid(format!("undeclared field `{key}`")))
    }
    pub fn dispatchable(&self, t: &Ticket) -> bool {
        t.work.backlog.as_ref().map_or(true, |b| {
            self.backlogs.get(b).is_some_and(|cfg| cfg.dispatch)
        })
    }
    pub fn validate_targets(&self, t: &Ticket, ids: &BTreeSet<&str>) -> Result<()> {
        for link in &t.work.links {
            if link.revision.is_none()
                && self
                    .relations
                    .get(&link.relation)
                    .is_some_and(|r| r.target == Target::Ticket)
                && !ids.contains(link.target.as_str())
            {
                return Err(Error::Invalid(format!(
                    "{}: missing {} target `{}`",
                    t.id, link.relation, link.target
                )));
            }
        }
        Ok(())
    }
    pub fn missing_fields<'a>(&'a self, t: &Ticket, status: &str) -> Vec<&'a str> {
        self.fields
            .iter()
            .filter(|(k, f)| {
                f.required_in.iter().any(|s| s.eq_ignore_ascii_case(status))
                    && (f.kinds.is_empty()
                        || t.work
                            .kind
                            .as_ref()
                            .is_some_and(|kind| f.kinds.contains(kind)))
                    && t.work
                        .fields
                        .get(*k)
                        .map_or(true, |v| v.as_str().is_some_and(|s| s.trim().is_empty()))
            })
            .map(|(key, _)| key.as_str())
            .collect()
    }
    pub fn validate_ticket(&self, t: &Ticket) -> Result<()> {
        let w = &t.work;
        let invalid = |msg: String| Error::Invalid(format!("{}: {msg}", t.id));
        if !self.kinds.is_empty() && w.kind.is_none() {
            return Err(invalid("missing ticket kind".into()));
        }
        if let Some(k) = &w.kind {
            let kind = self
                .kinds
                .get(k)
                .ok_or_else(|| invalid(format!("unknown kind `{k}`")))?;
            if kind.backlog.is_some() && kind.backlog != w.backlog {
                return Err(invalid(format!("wrong backlog for kind `{k}`")));
            }
        }
        if let Some(b) = &w.backlog {
            if !self.backlogs.contains_key(b) {
                return Err(invalid(format!("unknown backlog `{b}`")));
            }
        }
        for m in &w.moves {
            if !m
                .position
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                || m.position.is_empty()
                || m.position.ends_with('0')
                || m.by.trim().is_empty()
                || m.reason.trim().is_empty()
                || m.backlog.is_empty()
            {
                return Err(invalid("invalid rank movement".into()));
            }
        }
        for (k, v) in &w.fields {
            let f = self.field(k)?;
            if !f.valid(v)
                || (!f.kinds.is_empty()
                    && !w.kind.as_ref().is_some_and(|kind| f.kinds.contains(kind)))
            {
                return Err(invalid(format!("invalid field `{k}` for ticket: {v}")));
            }
        }
        if let Some(k) = self.missing_fields(t, &t.status).first() {
            return Err(invalid(format!(
                "field `{k}` is required in `{}`",
                t.status
            )));
        }
        let mut unique = BTreeSet::new();
        for link in &w.links {
            let rel = self
                .relations
                .get(&link.relation)
                .ok_or_else(|| invalid(format!("unknown relation `{}`", link.relation)))?;
            if !unique.insert(link)
                || link.target.trim().is_empty()
                || link.target.chars().any(char::is_control)
                || link
                    .revision
                    .as_ref()
                    .is_some_and(|s| s.trim().is_empty() || s.chars().any(char::is_control))
            {
                return Err(invalid("duplicate or invalid record link".into()));
            }
            match rel.target {
                Target::Ticket => {
                    validate_slug(&link.target)?;
                    if link.target == t.id {
                        return Err(invalid("cannot link a ticket to itself".into()));
                    }
                }
                Target::File => {
                    let p = link.target.split('#').next().unwrap_or_default();
                    if p.is_empty()
                        || p.split('/').any(|s| matches!(s, "" | ".." | "."))
                        || p.contains([':', '\\'])
                    {
                        return Err(invalid(
                            "file link must be relative to the repository".into(),
                        ));
                    }
                }
                Target::Record => {}
            }
        }
        Ok(())
    }
}

impl Ticket {
    pub fn set_work(&mut self, work: Work) -> Result<()> {
        if self.work == work {
            return Ok(());
        }
        self.doc.set_mapping(
            "tkt",
            &serde_json::to_value(&work).map_err(|e| Error::Internal(e.to_string()))?,
        )?;
        self.work = work;
        Ok(())
    }
}
