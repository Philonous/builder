use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU32;
use yansi::Paint as _;

use super::eval;
use super::parameters::{Parameter, Parameters};
use super::value::record;
use super::value::Ident;
use super::value::{RecordPattern, RecordSchemas, Value};
use crate::error::{self, Spanned, WithSpan};
use crate::log::blog;
use crate::model::eval::{Lookup, RecordId, ResolvedRef};
use crate::model::value::{DisplayWith, WithDisplayCtxExt};
use crate::nodehasher::{HashNode, NodeHasher};
use crate::util::OrNA;
use database::{Database, DatabaseEntry};
use lasso::Rodeo;
use tracing;

pub mod database;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Target type {0} is already declared")]
    DuplicateTargetType(String),
    #[error("Could not find target {0}")]
    TargetNotFound(String),
    #[error("Multiple rules matching target {0}")]
    AmbiguousTarget(String),
}

#[derive(Debug, Serialize, Deserialize, Hash, Clone)]
pub struct FastTrace {
    last_modified: Option<u64>, // Unix time, if available
    size: Option<u64>,          // In bytes, if available
}

impl std::fmt::Display for FastTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[tstamp:{} ;size:{}]",
            OrNA(&self.last_modified),
            OrNA(&self.size)
        )
    }
}

#[derive(
    Debug,
    PartialOrd,
    Ord,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Hash,
    Clone,
    Default,
)]
pub struct Trace {
    pub hash: u64,
}

impl std::fmt::Display for Trace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[T:{:X}]", self.hash)
    }
}

/// Trace function determines the trace of the target such that when
/// the trace stays the same, the target hasn't changed
///
/// Fast trace function
#[derive(Clone, Copy)]
pub enum TraceFun {
    Builtin {
        // Return of None means resource does not exist
        fast: fn(
            &Target,
            eval::ResolvedRef<'_>,
        ) -> Result<TraceFunResult<FastTrace>, eval::Error>,
        trace: fn(
            &Target,
            eval::ResolvedRef<'_>,
        ) -> Result<TraceFunResult<Trace>, eval::Error>,
    },
}

// Function for displaying a target (e.g. special syntax for files or tasks)
#[derive(Clone, Copy)]
pub enum DisplFun {
    Builtin {
        fmt: fn(
            &Target,
            eval::ResolvedRef<'_>,
            &mut std::fmt::Formatter,
        ) -> std::fmt::Result,
    },
}

impl DisplFun {
    pub fn fmt(
        &self,
        // TODO
        target: &Target,
        resolved: eval::ResolvedRef<'_>,
        f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        match self {
            Self::Builtin { fmt } => fmt(target, resolved, f),
        }
    }
}

impl Default for DisplFun {
    fn default() -> Self {
        Self::Builtin {
            fmt: |_, _, _f| Ok(()),
        }
    }
}

impl std::fmt::Debug for DisplFun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<DisplFun>")
    }
}

#[derive(Clone, Debug, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TraceFunResult<T> {
    /// Resource does not have a trace function
    NoTrace,
    /// Resource does not exist
    DoesNotExist,
    /// Found a trace
    Trace(T),
}

impl<T> TraceFunResult<T> {
    pub fn to_option(self) -> Option<T> {
        match self {
            TraceFunResult::NoTrace => None,
            TraceFunResult::DoesNotExist => None,
            TraceFunResult::Trace(t) => Some(t),
        }
    }
}

impl TraceFun {
    fn fast(
        &self,
        target: &Target,
        resolved: eval::ResolvedRef<'_>,
    ) -> Result<TraceFunResult<FastTrace>, eval::Error> {
        match self {
            TraceFun::Builtin { fast, .. } => fast(target, resolved),
        }
    }
    fn trace(
        &self,
        target: &Target,
        resolved: eval::ResolvedRef<'_>,
    ) -> Result<TraceFunResult<Trace>, eval::Error> {
        match self {
            TraceFun::Builtin { trace, .. } => trace(target, resolved),
        }
    }
}

impl Default for TraceFun {
    fn default() -> Self {
        TraceFun::Builtin {
            fast: |_, _| Ok(TraceFunResult::NoTrace),
            trace: |_, _| Ok(TraceFunResult::NoTrace),
        }
    }
}

impl std::fmt::Debug for TraceFun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<TraceFun>")
    }
}

#[derive(Debug, Default, PartialOrd, PartialEq, Ord, Eq, Clone, Copy, Hash)]
pub struct ModuleId(usize);

#[derive(Debug, Default, Clone)]
pub struct Module {
    pub name: Vec<Ident>,
    pub workdir: PathBuf,
}

impl DisplayWith for Module {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        resolved: eval::ResolvedRef<'_>,
    ) -> std::fmt::Result {
        for i in self.name.iter() {
            write!(f, "{}:", resolved.get(*i))?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Modules(Vec<Module>);

impl Modules {
    pub fn new(basedir: PathBuf) -> Self {
        // Instantiate with root module as default
        Modules(vec![Module {
            name: Vec::with_capacity(0),
            workdir: basedir,
        }])
    }
    pub fn find(&self, name: &[Ident]) -> Option<ModuleId> {
        self.0.iter().position(|md| md.name == name).map(ModuleId)
    }
}

impl std::ops::Index<ModuleId> for Modules {
    type Output = Module;

    fn index(&self, index: ModuleId) -> &Self::Output {
        &self.0[index.0 as usize]
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TargetType {
    pub id: TargetTypeId,
    // Schema that defines how we refer to targets of this type
    pub schema: RecordId,
    pub name_is: usize,
    pub trace: TraceFun,
    pub display: DisplFun,
}

#[derive(Debug, Clone)]
pub struct TargetResult {
    pub value: Value,
    // Some target types like tasks don't produce traces
    pub trace: Option<Trace>,
    // True if the rule ran, false if it was skipped because its
    // dependencies were clean
    // TODO
    pub ran: bool,
    // Did the trace change from before to after the run
    // Only used for reporting
    pub clean: bool,
}

impl TargetType {
    /// Construct the target record from the name (e.g. from CLI)
    pub fn target_from_name(
        &self,
        resolved: eval::ResolvedRef<'_>,
        name: &str,
    ) -> Option<Target> {
        let schema = resolved.get(self.schema);
        let mut values = Vec::with_capacity(schema.fields.0.len());
        for (ix, (_ident, param)) in schema.fields.0.iter().enumerate() {
            let v = if self.name_is == ix {
                Value::String(name.to_owned())
            } else {
                param.default.clone()?
            };
            values.push(v);
        }
        Some(Target {
            record: record::Record {
                schema: self.schema,
                values,
            },
            module: ModuleId(0),
        })
    }

    /// Name of this target type (e.g. for debug displ.ay)
    pub fn display_name<'a>(&self, ctx: &'a ResolvedRef<'_>) -> &'a str {
        ctx.get(ctx.get(self.schema).name)
    }
}

#[derive(Debug, Default)]
pub struct TargetTypes(Vec<TargetType>);

impl TargetTypes {
    pub fn find_by_record(&self, r: &record::Record) -> Option<&TargetType> {
        self.0.iter().find(|tt| tt.schema == r.schema)
    }
}

impl std::ops::Index<TargetTypeId> for TargetTypes {
    type Output = TargetType;

    fn index(&self, index: TargetTypeId) -> &Self::Output {
        &self.0[index.0]
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TargetTypeId(pub usize);

impl TargetTypes {
    pub fn register(
        &mut self,
        interner: &mut Rodeo,
        records: &mut RecordSchemas,
        request_name: &str,
        request_fields: Parameters,
        name_is: usize,
        trace: TraceFun,
        display: DisplFun,
    ) -> Result<TargetType, Error> {
        let req_id = records
            .register(interner, request_name, request_fields)
            .map_err(|record::Error::DuplicateRecordSchema(s)| {
            Error::DuplicateTargetType(s)
        })?;
        let target_type = TargetType {
            id: TargetTypeId(self.0.len()),
            schema: req_id,
            name_is,
            trace,
            display,
        };
        self.0.push(target_type);
        return Ok(target_type);
    }

    pub fn find_by_schema(
        &self,
        schema: RecordId,
    ) -> Option<(TargetTypeId, &TargetType)> {
        self.0.iter().enumerate().find_map(|(ix, tt)| {
            if tt.schema == schema {
                Some((TargetTypeId(ix), tt))
            } else {
                None
            }
        })
    }
}

const FILE_TRACE_FUN: TraceFun = TraceFun::Builtin {
    fast: |target, resolved| {
        let module = resolved.get(target.module);
        let rec = &target.record;
        let base_dir = &module.workdir;
        let path = base_dir
            .join(module.workdir.join(rec.values[0].expect_string(resolved)?));

        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(TraceFunResult::DoesNotExist)
            }
            Err(e) => Err(e)?,
        };

        Ok(TraceFunResult::Trace(FastTrace {
            size: Some(meta.len()),
            last_modified: Some(
                meta.modified()?
                    .duration_since(std::time::UNIX_EPOCH)
                    // File creation time before UNIX EPOCH: return 0
                    .unwrap_or_default()
                    .as_secs(),
            ),
        }))
    },
    trace: |target, resolved| {
        let module = resolved.get(target.module);
        let rec = &target.record;
        let base_dir = &module.workdir;
        let path = base_dir
            .join(module.workdir.join(rec.values[0].expect_string(resolved)?));
        tracing::debug!(
            "FILE_TRACE_FUN: tracing {}",
            path.to_str().unwrap_or("can't display path")
        );
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(TraceFunResult::DoesNotExist)
            }
            Err(e) => Err(e)?,
        };
        let hash = rapidhash::v3::rapidhash_v3_file_inline::<
            &std::fs::File,
            false,
        >(&file, &rapidhash::v3::DEFAULT_RAPID_SECRETS)?;
        tracing::debug!("traced file {}: {:X}", path.to_string_lossy(), hash);
        Ok(TraceFunResult::Trace(Trace { hash }))
    },
};

const FILE_DISPL_FUN: DisplFun = DisplFun::Builtin {
    fmt: |target, resolved, f| {
        let module = resolved.get(target.module);
        if module.name.len() > 0 {
            write!(f, "{}:", module.with_ctx(resolved))?;
        }
        write!(
            f,
            "./{}",
            target.record.values[0].expect_string(resolved).unwrap()
        )
    },
};

pub fn register_target_type_file(
    interner: &mut Rodeo,
    records: &mut RecordSchemas,
    target_types: &mut TargetTypes,
) -> Result<TargetType, Error> {
    let request_parameters = Parameters::builder(interner)
        .add_static("path", None)
        .build();

    target_types.register(
        interner,
        records,
        "file",
        request_parameters,
        0,
        FILE_TRACE_FUN,
        FILE_DISPL_FUN,
    )
}

const TASK_DISPL_FUN: DisplFun = DisplFun::Builtin {
    fmt: |target, resolved, f| {
        let module = resolved.get(target.module);
        write!(
            f,
            "{}:{}",
            module.with_ctx(resolved),
            target.record.values[0].expect_string(resolved).unwrap()
        )
    },
};

pub fn register_target_type_task(
    interner: &mut Rodeo,
    records: &mut RecordSchemas,
    target_types: &mut TargetTypes,
) -> Result<TargetType, Error> {
    let name = interner.get_or_intern("name");
    let parameters = Parameters(vec![(
        Ident(name),
        Parameter {
            default: None,
            span: None,
        },
    )]);
    target_types.register(
        interner,
        records,
        "task",
        parameters,
        0,
        // Tasks don't have traces
        TraceFun::Builtin {
            fast: |_, _| Ok(TraceFunResult::NoTrace),
            trace: |_, _| Ok(TraceFunResult::NoTrace),
        },
        TASK_DISPL_FUN,
    )
}

#[derive(Debug, Default)]
pub struct Rule {
    pub kind: TargetTypeId,
    // Target name if the rule builds a single named target, mostly for CLI
    pub target: Option<String>,
    // Determine if requested resource can be built by this rule
    pub pattern: RecordPattern,
    // Resolved variable slots for rule parameters
    pub slots: eval::Slots,
    // How to match target arguments to rule parameter slots. If the
    // ith entry is k, then put the kth value of the target record
    // into slot i
    pub matchers: Vec<usize>,
    pub block: eval::Block,
    pub module: ModuleId,
    pub hash: u64,
}

impl HashNode for Rule {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("rule");
        h.append_to_hash(h.ctx.get(h.ctx.get(self.kind).schema));
        h.append_to_hash(&self.pattern);
        h.append_to_hash(&self.block);
        h.append_to_hash(&h.ctx.get(self.module).name);
    }
}

// List of independent dependencies (each group can be run in parallel)
#[derive(Debug)]
pub struct Dependencies(Vec<Vec<database::Dependency>>);

impl Dependencies {
    // Invariants
    // * Contains at least 1 (possibly empty vec)
    // * Only the last vec is allowed to be empty
    pub fn new() -> Self {
        Dependencies(vec![vec![]])
    }
    pub fn add(&mut self, dep: database::Dependency) {
        self.0.last_mut().unwrap().push(dep);
        tracing::trace!("Added outstanding dependency, deps now: {:?}", self.0);
    }
    // We encountered a barrier, start a new group
    pub fn new_layer(&mut self) {
        // There is at least one element in self.0 according to
        // invariant
        if self.0.last().unwrap().len() > 0 {
            self.0.push(vec![]);
        }
    }

    pub fn len(&self) -> usize {
        self.0.iter().map(|v| v.len()).sum()
    }
}

impl Rule {
    // (Only) Run the code
    pub fn execute(
        &self,
        resolved: eval::ResolvedRef<'_>,
        scheduler: &mut Scheduler,
        target: &Target,
    ) -> Result<(Value, Dependencies), error::Spanned<eval::Error>> {
        let mut variables = Default::default();
        let mut dependencies: Dependencies = Dependencies::new();
        let mut outstanding = Vec::new();
        let res = {
            let mut ctx = eval::EvalContext {
                variables: &mut variables,
                resolved,
                scheduler,
                dependencies: &mut dependencies,
                outstanding: &mut outstanding,
                module: self.module,
            };
            // Fill in rule parameters with argument record elements,
            let mut slots = self.slots.clone();
            for (to, from) in self.matchers.iter().enumerate() {
                slots.0[to].value = eval::SlotState::Value(
                    target.record.values[*from].clone().into(),
                );
            }
            // Run the rule block
            let res = {
                let mut scope = ctx.enter(slots);
                // tracing::trace!("Starting build");
                self.block
                    .run(&mut scope)?
                    .force(&mut scope)
                    .without_span()?
            };
            tracing::trace!("Outstanding deps: {:?}", &ctx.outstanding);
            ctx.flush_dependencies().without_span()?;
            res
        };

        Ok((res, dependencies))
    }

    // Check if the rule builds the named target (e.g. from cli)
    pub fn matches_target(&self, s: &str) -> bool {
        match &self.target {
            None => false,
            Some(n) => n == s,
        }
    }

    // Schedule remembered dependencies, check if they are all clean
    fn remembered_deps_clean(
        scheduler: &mut Scheduler,
        resolved: eval::ResolvedRef<'_>,
        tgt: &str,
        c: &DatabaseEntry,
    ) -> Result<bool, error::Spanned<eval::Error>> {
        // We can process dependencies within each layer in parallel, because
        // there are no data dependencies between them. If the layer is clean,
        // we continue to the next layer - the output would have been the same,
        // hence we assume the rule would take the same path (we assume that
        // build rules are deterministic up to semantic equivalence)
        for layer in &c.dependencies {
            // First schedule all dependencies
            for dep in layer {
                scheduler.schedule_target(resolved, &dep.target)?;
            }
            // Now demand them (splitting schedule/demand
            // anticipates parallel scheduler and works
            // just fine for the sequential one)
            for dep in layer {
                // let dep = target.record.with_ctx(resolved).to_string();
                let res =
                    scheduler.demand(resolved, &dep.target).without_span()?;

                let trace_clean = match (&res.trace, &dep.trace) {
                    // If the target does not produce a trace (e.g. tasks), we
                    // consider its trace clean if it didn't run
                    (None, None) => !res.ran,
                    (Some(l), Some(r)) => l == r,
                    // Missing traces (DoesNoTexist) are always
                    // considered misses
                    (_, _) => false,
                };

                // Also check that the return value matches
                if !(trace_clean && res.value == dep.result) {
                    let dep_str = dep.target.with_ctx(resolved).to_string();
                    tracing::info!(
                        "Dependency {dep_str} not clean, running {tgt}",
                    );
                    // Found a dirty dependency. We stop querying dependencies,
                    // since a changed dependency might change the path the
                    // build takes after and continue by building the
                    // rule. Dependencies will be re-requested - but that's
                    // fine, it will use the cached results
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn run(
        &self,
        resolved: eval::ResolvedRef<'_>,
        scheduler: &mut Scheduler,
        target: &Target,
    ) -> Result<TargetResult, error::Spanned<eval::Error>> {
        let target_type = resolved.get(self.kind);
        let tgt = target.with_ctx(resolved).to_string();

        tracing::error_span!("target", target = tgt);

        let before_trace =
            target_type.trace.trace(target, resolved).without_span()?;

        let cached = scheduler.database.get(target).cloned();

        // Check cached traces and dependencies to decide if the target needs to
        // be built
        // `return`s out of the function if no build is necessary
        match cached {
            Some(c) => {
                let trace_clean = match (&before_trace, &c.trace) {
                    // Target type doesn't have traces (e.g. a task), we
                    // consider this "clean", though dependency might force a
                    // build anyway.
                    (TraceFunResult::NoTrace, None) => true,
                    (TraceFunResult::Trace(b), Some(c)) => b == c,
                    // Missing resource (DoesNotExist) is always
                    // considered a miss
                    _ => false,
                };
                // Check that the rule hasn't changed - changing the rule always
                // requires a rebuild
                let rule_unchanged = self.hash == c.rule_hash;
                if rule_unchanged
                    && trace_clean
                    && Rule::remembered_deps_clean(
                        scheduler, resolved, &tgt, &c,
                    )?
                {
                    // Check has decided that target doesn't need to be
                    // built. Leaving function
                    blog!(info, target = tgt, "Target is up to date");

                    return Ok(TargetResult {
                        // Use remembered value
                        value: c.result,
                        trace: before_trace.clone().to_option(),
                        ran: false,
                        clean: true,
                    });
                };
            }
            // Nothing cached, continue
            _ => {}
        };
        // Check has decided that the target needs to be built

        blog!(info, target = tgt, "Starting");
        let (value, dependencies) =
            match self.execute(resolved, scheduler, target) {
                Ok((v, dependencies)) => (v, dependencies),
                Err(e) => {
                    // TODO: Make use of span
                    blog!(
                        error,
                        target = target.with_ctx(resolved),
                        "Target failed: {}",
                        e.inner
                    );
                    return Err(e);
                }
            };

        match value {
            Value::Unit => {
                blog!(info, target = tgt, "Target finished");
            }
            _ => {
                blog!(
                    info,
                    target = tgt,
                    "Target finished, return value: {}",
                    value.with_ctx(resolved)
                );
            }
        }
        if dependencies.len() > 0 {
            tracing::debug!(
                "Target {} registered dependencies: {:?}",
                tgt,
                dependencies
            );
        }

        // TODO: Make use of fast trace
        // let fast_trace = target_type.trace.fast(resolved, &target).without_span()?;
        let after_trace =
            match target_type.trace.trace(&target, resolved).without_span()? {
                TraceFunResult::NoTrace => None,
                TraceFunResult::DoesNotExist => {
                    let tgt = target.with_ctx(resolved).to_string();
                    blog!(error, "Target {} did not produce a resource", tgt);
                    return Err(eval::Error::TargetProducedNoResource(tgt))
                        .without_span();
                }
                TraceFunResult::Trace(t) => Some(t),
            };
        scheduler
            .database
            .add(
                DatabaseEntry {
                    target: target.clone(),
                    fast_trace: None, // TODO
                    trace: after_trace.clone(),
                    rule_hash: self.hash,
                    result: value.clone(),
                    dependencies: dependencies.0,
                },
                resolved,
            )
            .unwrap();

        after_trace
            .as_ref()
            .map(|trace| tracing::info!("Target finished, trace: {}", trace));

        let clean = match (&before_trace, &after_trace) {
            (TraceFunResult::Trace(b), Some(a)) if b == a => {
                blog!(info, target = tgt, "Target is unchanged");
                true
            }
            _ => false,
        };

        Ok(TargetResult {
            value,
            trace: after_trace,
            ran: true,
            clean,
        })
    }
}

#[derive(Default, Debug)]
pub struct Rules(pub Vec<Rule>);

#[derive(Default, Hash, Debug, PartialEq, Eq, Clone, Copy)]
pub struct RuleId(usize);

impl std::ops::Index<RuleId> for Rules {
    type Output = Rule;

    fn index(&self, index: RuleId) -> &Self::Output {
        &self.0[index.0]
    }
}

impl Rules {
    pub fn add(&mut self, t: Rule) -> Result<(), Error> {
        self.0.push(t);
        // TODO: Check for target collisions so find_by_target never fails
        Ok(())
    }
    pub fn find_by_target(&self, s: &str) -> Result<&Rule, Error> {
        match self
            .0
            .iter()
            .filter(|t| t.matches_target(s))
            .collect::<Vec<_>>()[..]
        {
            [] => Err(Error::TargetNotFound(String::from(s))),
            [t] => Ok(t),
            _ => Err(Error::AmbiguousTarget(String::from(s))),
        }
    }
    pub fn targets(&self) -> impl Iterator<Item = &str> {
        self.0.iter().filter_map(|t| t.target.as_deref())
    }

    pub fn match_(
        &self,
        resolved: eval::ResolvedRef<'_>,
        target: &Target,
    ) -> Result<Option<RuleId>, eval::Error> {
        // Filter rules that match the given target
        let candidates = self
            .0
            .iter()
            .enumerate()
            .filter(|(_ix, rule)| {
                rule.module == target.module
                    && rule.pattern.matches(&target.record)
            })
            .collect::<Vec<_>>();

        // Find the most specific rule
        let (mut ix, mut cand) = match candidates.first() {
            Some((ix, c)) => (*ix, *c),
            None => return Ok(None),
        };
        for (i, p) in &candidates[1..] {
            if p.pattern.patterns.cmp_specificity(&cand.pattern.patterns)
                == Some(Ordering::Greater)
            {
                cand = *p;
                ix = *i;
            }
        }
        // Check that this maximum is the (unique) greatest element
        if candidates.iter().all(|(i, p)| {
            *i == ix
                || cand.pattern.patterns.cmp_specificity(&p.pattern.patterns)
                    == Some(Ordering::Greater)
        }) {
            Ok(Some(RuleId(ix)))
        } else {
            Err(eval::Error::AmbiguousTarget(
                target.with_ctx(resolved).to_string(),
            ))
        }
    }
}

#[derive(Debug)]
enum TargetState {
    Requested,
    Running,
    Done(TargetResult),
    Leaf(Option<Trace>),
    Error(Spanned<eval::Error>),
}

#[derive(Debug)]
struct RequestedTarget {
    kind: TargetTypeId,
    state: TargetState,
    seq: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub module: ModuleId,
    // Invariant: The record matches the target type's schema
    pub record: record::Record,
}

impl DisplayWith for Target {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
        resolved: eval::ResolvedRef<'_>,
    ) -> std::fmt::Result {
        if let Some(target_type) =
            resolved.target_types.find_by_record(&self.record)
        {
            // Target resolves to a target type. Use the target type's display
            // function to format the target
            target_type.display.fmt(self, resolved, f)
        } else {
            // Target record does not resolve to a target type. Use a
            // generic formatting method
            write!(
                f,
                "{}:{}",
                resolved.get(self.module).with_ctx(resolved),
                self.record.with_ctx(resolved)
            )
        }
    }
}

#[derive(Debug, Hash, PartialEq, Eq)]
pub struct Dependency {
    rule: RuleId,
    record: record::Record,
}

// single-threaded scheduler
pub struct Scheduler {
    next: AtomicU32,
    requested: HashMap<Target, RequestedTarget>,
    database: Database,
    // The base dir the entire build runs in (not to be confused with the directory a *module* runs in)
    pub base_dir: PathBuf,
}

impl Scheduler {
    pub fn new(base_dir: PathBuf, database: Database) -> Self {
        Self {
            next: AtomicU32::new(0),
            requested: Default::default(),
            database,
            base_dir,
        }
    }

    fn next_seq(&self) -> u32 {
        self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    pub fn leaf_resource(
        &mut self,
        resolved: eval::ResolvedRef<'_>,
        target: &Target,
    ) -> Result<(TargetTypeId, Option<Trace>), Spanned<eval::Error>> {
        // Find the resource type the requests demands
        let Some(target_type) = ({
            let tt = resolved.target_types.find_by_record(&target.record);
            tracing::debug!(
                "Leaf resource {} is of target type \"{}\"",
                target.with_ctx(resolved),
                tt.map_or("None", |x| x.display_name(&resolved))
            );
            tt
        }) else {
            return Err(eval::Error::NotATargetType(
                target.record.with_ctx(resolved).to_string(),
            ))
            .without_span();
        };

        let trace =
            match target_type.trace.trace(target, resolved).without_span()? {
                TraceFunResult::NoTrace => None,
                TraceFunResult::DoesNotExist => {
                    let tgt = target.with_ctx(resolved).to_string();
                    blog!(
                        error,
                        "{} {} does not exist but is required",
                        target_type.display_name(&resolved),
                        tgt
                    );
                    return Err(eval::Error::MissingLeaf(format!(
                        "{} {}",
                        target_type.display_name(&resolved),
                        tgt
                    )))
                    .without_span();
                }
                TraceFunResult::Trace(t) => Some(t),
            };
        // Check trace function
        Ok((target_type.id, trace))
    }

    // After finding that the requested dependency is a declared
    // target, we add it
    pub fn schedule_target(
        &mut self,
        resolved: eval::ResolvedRef<'_>,
        target: &Target,
        // Resolved rule
    ) -> Result<(), Spanned<eval::Error>> {
        match self.requested.get(target) {
            None => {
                tracing::trace!("New target {:?} requested", target);
                match resolved.rules.match_(resolved, &target).without_span()? {
                    Some(rule) => {
                        self.requested.insert(
                            target.clone(),
                            RequestedTarget {
                                kind: resolved.get(rule).kind,
                                seq: self.next_seq(),
                                state: TargetState::Requested,
                            },
                        );
                    }
                    // No rule matches requested resource, treat it as leaf
                    None => {
                        let (target_type, trace) =
                            self.leaf_resource(resolved, target)?;
                        self.requested.insert(
                            target.clone(),
                            RequestedTarget {
                                kind: target_type,
                                seq: self.next_seq(),
                                state: TargetState::Leaf(trace),
                            },
                        );
                    }
                };

                Ok(())
            }
            // Target was already built
            Some(s) => match &s.state {
                TargetState::Leaf(_) => {
                    tracing::trace!("Re-request leaf resource {:?}", target);
                    Ok(())
                }
                TargetState::Done(_) => {
                    tracing::trace!("Target {:?} was already done", target);
                    Ok(())
                }
                TargetState::Running => {
                    // This won't work with the parallel scheduler
                    // since a diamond dependency might schedule the
                    // target while another path legally requests it
                    tracing::error!("Target {:?} is circular", target);
                    Err(eval::Error::CircularDependency(
                        target.with_ctx(resolved).to_string(),
                    ))
                    .without_span()
                }
                TargetState::Error(_) => {
                    tracing::trace!(
                        "Target {:?} had already finished with an error",
                        target
                    );
                    Err(eval::Error::DependencyError(
                        target.with_ctx(resolved).to_string(),
                    ))
                    .without_span()
                }
                // Multiple need() on the same target - that's OK
                TargetState::Requested => {
                    tracing::trace!(
                    "Target {:?} had already been requested but was not yet finished",
                    target
                );
                    Ok(())
                }
            },
        }?;
        Ok(())
    }

    // pub fn schedule(
    //     &mut self,
    //     resolved: eval::ResolvedRef<'_>,
    //     request: &record::Record,
    //     cwd: &Path,
    //     // Resolved target
    // ) -> Result<TargetId, Spanned<eval::Error>> {
    //     match resolved.targets.match_(resolved, &request).without_span()? {
    //         // Requested dependency is a declared target
    //         Some(target) => self.schedule_target(resolved, request, target),
    //         // Requested dependency is not declared, handle it as a
    //         // leaf resource
    //         None => {
    //             // Find the resource type the requests demands
    //             let Some((ttid, target_type)) =
    //                 resolved.target_types.find_by_request(request.schema)
    //             else {
    //                 return Err(eval::Error::NotATargetType(
    //                     request.with_ctx(resolved).to_string(),
    //                 ))
    //                 .without_span();
    //             };

    //             // Fetch the trace for the resource
    //             let Some(trace) = target_type
    //                 .trace
    //                 .trace(resolved, request, cwd)
    //                 .without_span()?
    //             else {
    //                 return Err(eval::Error::DependencyNotFound(
    //                     request.with_ctx(resolved).to_string(),
    //                 ))
    //                 .without_span();
    //             };

    //             // TODO: Check leaf in database, write new value into database, if value has changed return unclean (?)
    //             todo!()
    //             // No target matches requested resource
    //         }
    //     }
    // }

    fn find_result(
        &self,
        resolved: eval::ResolvedRef<'_>,
        target: &Target,
    ) -> Result<Option<TargetResult>, eval::Error> {
        match &self
            .requested
            .get(target)
            .expect("find_result on resource that has not been scheduled")
            .state
        {
            TargetState::Done(v) => Ok(Some(v.clone())),
            // TODO: Check if this makes sense
            TargetState::Leaf(trace) => Ok(Some(TargetResult {
                value: Value::Unit,
                trace: trace.clone(),
                ran: false,
                clean: true,
            })),
            TargetState::Error(_) => Err(eval::Error::DependencyError(
                target.with_ctx(resolved).to_string(),
            )),
            TargetState::Requested | TargetState::Running => Ok(None),
        }
    }

    fn run_one(
        &mut self,
        resolved: eval::ResolvedRef<'_>,
        target: &Target,
    ) -> Result<TargetResult, eval::Error> {
        let rule =
            resolved.rules.match_(resolved, &target)?.ok_or_else(|| {
                eval::Error::DependencyNotFound(
                    target.with_ctx(resolved).to_string(),
                )
            })?;
        (*self.requested.get_mut(&target).expect("run_one")).state =
            TargetState::Running;
        match resolved.get(rule).run(resolved, self, &target) {
            Ok(res) => {
                (*self
                    .requested
                    .get_mut(&target)
                    // add() has added the item to requested as well
                    .expect("run_one"))
                .state = TargetState::Done(res.clone());
                Ok(res)
            }
            Err(e) => {
                let tgt = target.with_ctx(resolved).to_string();
                blog!(error, target = tgt, "Target failed with: {e}");
                (*self
                    .requested
                    .get_mut(&target)
                    // Entry must exist by construction
                    .expect("flush"))
                .state = TargetState::Error(e);
                Err(eval::Error::DependencyError(tgt))
            }
        }
    }

    // Demand a single target
    pub fn demand(
        &mut self,
        resolved: eval::ResolvedRef<'_>,
        target: &Target,
    ) -> Result<TargetResult, eval::Error> {
        tracing::trace!("Resource {:?} demanded", target);
        // Check if value is already present
        match self.find_result(resolved, &target)? {
            // Target already finished, return result
            Some(v) => Ok(v),
            // Target still outstanding, run
            None => Ok(self.run_one(resolved, target)?),
        }
    }

    fn take(&mut self) -> HashMap<Target, RequestedTarget> {
        self.next.store(0, std::sync::atomic::Ordering::Relaxed);
        std::mem::take(&mut self.requested)
    }

    // Entrypoint for main
    // Errors when the targets could not be added
    pub fn demand_all(
        &mut self,
        resolved: eval::ResolvedRef<'_>,
        targets: &[Target],
    ) -> Result<Vec<TargetReport>, Spanned<eval::Error>> {
        for r in targets {
            self.schedule_target(resolved, r)?;
        }

        let mut res = Vec::with_capacity(targets.len());
        for r in targets.into_iter() {
            let _ = self
                .demand(resolved, r)
                .without_span()
                .map(|v| res.push(v.value));
        }

        let mut report: Vec<TargetReport> = self
            .take()
            .into_iter()
            .filter_map(|(target, st)| {
                Some(TargetReport {
                    seq: st.seq,
                    target: target.with_ctx(resolved).to_string(),
                    result: match st.state {
                        TargetState::Error(error) => {
                            ReportResult::Error { error }
                        }

                        // TODO: Check that this state can be reached and corresponds to a cancelled dependency
                        TargetState::Leaf(_) => None?,
                        TargetState::Requested => ReportResult::Cancelled,
                        TargetState::Running => ReportResult::Cancelled,
                        TargetState::Done(res) if res.ran => {
                            ReportResult::Success {
                                clean: res.clean,
                                value: res.value,
                            }
                        }
                        TargetState::Done(_res) => ReportResult::Skipped,
                    },
                })
            })
            .collect();
        report.sort_unstable_by_key(|r| r.seq);
        Ok(report)
    }
}

// Reporting
////////////

#[derive(Debug)]
pub enum ReportResult {
    /// Target was built successfully
    Success {
        clean: bool,
        value: eval::Value,
    },
    /// Scheduler decided rule did not need to be run (e.g. cache
    /// hit, dependencies clean)
    Skipped,
    /// Scheduled to run but not finished, e.g. build failed
    /// before target was handled
    Cancelled,
    Error {
        error: Spanned<eval::Error>,
    },
}

pub struct TargetReport {
    /// Rendered name
    pub seq: u32,
    pub target: String,
    pub result: ReportResult,
}

impl TargetReport {
    pub fn pprint(&self, sources: impl ariadne::Cache<()>) {
        // Status colour
        let (color) = match &self.result {
            ReportResult::Success { .. } => (yansi::Color::Green),
            ReportResult::Skipped => (yansi::Color::White),
            ReportResult::Cancelled => (yansi::Color::Yellow),
            ReportResult::Error { .. } => (yansi::Color::Red),
        };
        eprint!("[{}] ", self.target.paint(yansi::Color::BrightBlue));
        match &self.result {
            ReportResult::Success { clean, value } => {
                eprint!("{}", "completed".paint(color));
                if *clean {
                    eprint!(" (no changes)")
                }
            }
            ReportResult::Skipped => {
                eprint!("{}", "skipped".paint(color))
            }
            ReportResult::Cancelled => {
                eprint!("{}", "cancelled".paint(color))
            }
            ReportResult::Error { error } => {
                eprint!("{}\n", "error: ".paint(color),);
                error::report(error).print(sources).unwrap()
            }
        }
        eprintln!("")
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{parse, resolve};

    impl Rule {
        pub fn parsed_one(s: &str) -> Self {
            let ast = parse(s);
            match <[Rule; 1]>::try_from(
                resolve(s, ast, Default::default(), &PathBuf::from("."))
                    .rules
                    .0,
            ) {
                Ok([rule]) => rule,
                Err(rules) => panic!("Found {} rules, expected 1", rules.len()),
            }
        }
    }

    fn h(s: &str) -> u64 {
        Rule::parsed_one(s).hash
    }

    #[test]
    /// Changing the rule should lead to different hashes
    fn rule_change_changes_hash() {
        assert_ne!(h(r#"rule ./1 {`ls`}"#), h(r#"rule ./1 {`ls -l`}"#))
    }

    #[test]
    /// Test that whitespaces and some kinds of syntax sugar don't affect the
    /// hash
    fn rule_hash_no_semantic_change() {
        assert_eq!(
            h(r#"
rule ./1 {
  need( ./dep );
  `ls -al`
}
"#),
            h(r#"rule file(path="1"){need(file(path="dep"));`ls -al`}"#),
        );
    }

    #[test]
    /// Renaming a bound variable in a record pattern should not change the index
    fn rule_hash_parameter_rename() {
        assert_eq!(
            h(r#"rule file(path=a) { "{a}" }"#),
            h(r#"rule file(path=b) { "{b}" }"#),
        );
    }
    #[test]
    /// Renaming a bound variable in a let should not change the hash
    fn rule_hash_let_rename() {
        assert_eq!(
            h(r#"rule ./1 { let a = true; "{a}" }"#),
            h(r#"rule ./1 { let b = true; "{b}" }"#),
        );
    }
}
