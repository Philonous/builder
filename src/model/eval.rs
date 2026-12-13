use std::io::Read;
use std::io::Write;
use std::path::PathBuf;
use std::string::FromUtf8Error;

use lasso::Rodeo;
use lasso::RodeoResolver;

use super::command;
use super::parameters;
pub use super::value::{Type, Value};
use crate::error;
use crate::error::WithSpan;
use crate::model::rule::database;
use crate::model::rule::Target;
use crate::model::rule::TargetResult;
use crate::model::rule::{
    self, Module, ModuleId, Modules, Rule, RuleId, Rules, TargetType,
    TargetTypeId, TargetTypes,
};
use crate::model::value::display::{DisplayCtx, WithDisplayCtxExt};
use crate::model::value::{Ident, Record, RecordSchema, RecordSchemas};
use crate::nodehasher::HashNode;
use crate::nodehasher::NodeHasher;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    CommandError(#[from] command::Error),
    #[error("Variable {0} accessed before it was initialised")]
    UninitVariable(String),
    #[error("Variable {0} declared twice in the same block")]
    DoubleDeclare(String),
    #[error(
        "Type error, expected a {expected}, but value {display_value} is of type {found}"
    )]
    TypeError {
        expected: Type,
        found: Type,
        display_value: String,
    },
    #[error("{0}")]
    IOError(#[from] std::io::Error),
    #[error("Circular dependency in target {0}")]
    CircularDependency(String),
    #[error("Dependency {0} encountered an error")]
    DependencyError(String),
    #[error("Target {0} matches multiple rules")]
    AmbiguousTarget(String),
    #[error(
        "Dependency {0} has no corresponding rule and resource does not exist"
    )]
    DependencyNotFound(String),
    #[error("{0} was requested as a target but is not a target type")]
    NotATargetType(String),
    #[error("Assertion failed: {0}")]
    AssertionFailed(String),
    #[error("Error while handling build database")]
    DatabaseError,
    #[error("Target {0} did not produce a resource")]
    TargetProducedNoResource(String),
    #[error("Requred {0} does not exist")]
    MissingLeaf(String),
    #[error("Resource {0} is too large to be read")]
    TooLarge(String),
    #[error("{0}")]
    Utf8(#[from] FromUtf8Error),
}

#[derive(Debug, Clone, Default)]
pub struct Var {
    // How many nested contexts up (0 is current)
    pub nesting: usize,
    // Variable slot in the context
    pub slot: usize,
}

impl HashNode for Var {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("variable");
        h.append_to_hash(self.nesting);
        h.append_to_hash(self.slot);
    }
}

#[derive(Clone)]
pub enum FunBody {
    Builtin(fn(&mut EvalContext, &[Deferrable]) -> Result<Value, Error>),
    // TODO: custom functions
}

impl<'a> std::fmt::Debug for FunBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Builtin(_) => write!(f, "<builtin>"),
        }
    }
}

impl FunBody {
    pub fn exec<'b>(
        &self,
        args: &[Deferrable],
        ctx: &mut EvalContext<'b>,
    ) -> Result<Value, Error> {
        match self {
            Self::Builtin(f) => f(ctx, args),
        }
    }
}

#[derive(Debug)]
pub struct Fun {
    pub name: Ident,
    // If true, this function cannot commute with external effects So
    // we need to flush outstanding effects (e.g. requested targets
    // that have not yet run)
    pub barrier: bool,
    pub parameters: parameters::Parameters,
    pub body: FunBody,
}

#[derive(Debug, Default)]
pub struct Functions(Vec<Fun>);

impl Functions {
    pub fn find(&self, ident: Ident) -> Option<(FunId, &Fun)> {
        self.0
            .iter()
            .enumerate()
            .find(|(_, f)| f.name == ident)
            .map(|(ix, f)| (FunId(ix), f))
    }
}

impl<'a> std::ops::Index<FunId> for Functions {
    type Output = Fun;

    fn index(&self, index: FunId) -> &Self::Output {
        &self.0[index.0]
    }
}

#[derive(Debug, Clone)]
pub enum StringPart {
    Splice { var: Var, span: error::Span },
    Lit(String),
}

impl HashNode for StringPart {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("string_part");
        match self {
            StringPart::Splice { var, span: _ } => {
                h.node("splice");
                h.append_to_hash(var);
            }
            StringPart::Lit(v) => {
                h.node("lit");
                h.append_to_hash(v);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct FunId(pub usize);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct RecordId(pub usize);

// The actual expression value
#[derive(Debug, Default, Clone)]
pub enum ExprKind {
    Lit(Value),
    String(Vec<StringPart>),
    Var(Var),
    FunApp {
        fun: FunId,
        args: Vec<Expr>,
    },
    Need {
        // Box so we can have a recursive Expr => ExprKind
        request: Box<Expr>,
    },
    Record {
        schema: RecordId,
        fields: Vec<Expr>,
    },
    Command {
        executable: Box<Expr>,
        args: Vec<Expr>,
    },
    #[default]
    Unit,
}

impl HashNode for ExprKind {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("expr_kind");
        match self {
            ExprKind::Lit(value) => {
                h.node("lit");
                h.append_to_hash(value);
            }
            ExprKind::String(string_parts) => {
                h.node("string");
                h.append_to_hash(string_parts);
            }

            ExprKind::Var(var) => {
                h.node("var");
                h.append_to_hash(var);
            }

            ExprKind::FunApp { fun, args } => {
                h.node("fun_app");
                // Once there a custom functions, the hash of the function needs to be added here
                h.append_to_hash(h.ctx.get(*fun).name);
                h.append_to_hash(args);
            }
            ExprKind::Need { request } => {
                h.node("need");
                h.append_to_hash(&**request);
            }
            ExprKind::Record { schema, fields } => {
                h.node("record");
                h.append_to_hash(h.ctx.get(*schema));
                h.append_to_hash(fields);
            }
            ExprKind::Command { executable, args } => {
                h.node("command");
                h.append_to_hash(&**executable);
                h.append_to_hash(args);
            }
            ExprKind::Unit => {
                h.node("unit");
            }
        }
    }
}

// Expression with metadata
#[derive(Debug, Clone, Default)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Option<error::Span>,
}

impl HashNode for Expr {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.append_to_hash(&self.kind)
    }
}

impl<'a> From<Value> for Expr {
    fn from(value: Value) -> Self {
        Self {
            kind: ExprKind::Lit(value),
            span: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Deferrable {
    Deferred { target: Target },
    Immediate(Value),
}

impl From<Value> for Deferrable {
    fn from(value: Value) -> Self {
        Self::Immediate(value)
    }
}

impl Deferrable {
    pub fn force(&self, ctx: &mut EvalContext) -> Result<Value, Error> {
        Ok(match self {
            Deferrable::Deferred { target } => {
                // Forcing a value is a layer boundary - later
                // dependencies can depend on this value, so they have
                // to be in a new layer
                ctx.dependencies.new_layer();
                ctx.demand(ctx.resolved, target)?.value
            }
            Deferrable::Immediate(value) => value.clone(),
        })
    }
}

impl Expr {
    fn eval(
        &self,
        ctx: &mut EvalContext,
    ) -> Result<Deferrable, error::Spanned<Error>> {
        Ok(match &self.kind {
            ExprKind::Lit(val) => val.clone().into(),
            ExprKind::Var(var) => {
                ctx.read_var(var).with_opt_span(self.span)?.into()
            }
            ExprKind::Command { executable, args } => {
                // Commands can see effects of rules, so we need to flush
                ctx.flush_dependencies().without_span()?;
                let executable = executable
                    .eval(ctx)?
                    .force(ctx)
                    .with_opt_span(executable.span)?
                    .expect_string(ctx.resolved)
                    .with_opt_span(executable.span)?
                    .to_owned();

                let cmd = command::Command {
                    executable,
                    args: args
                        .into_iter()
                        .map(|arg| {
                            Ok(arg
                                .eval(ctx)?
                                .force(ctx)
                                .with_opt_span(arg.span)?
                                .expect_string(ctx.resolved)
                                .with_opt_span(arg.span)?
                                .to_owned())
                        })
                        .collect::<Result<_, _>>()?,
                    workdir: ctx.workdir().to_owned(),
                };
                cmd.exe().with_span_from(self.span)?;
                Value::Unit.into()
            }
            ExprKind::FunApp { fun, args } => {
                let fun = ctx.resolved.get(*fun);
                // Functions with observable effects need outstanding
                // targets to be flushed before they can run
                if fun.barrier {
                    ctx.flush_dependencies().with_opt_span(self.span)?;
                }
                let mut args_acc = Vec::with_capacity(args.len());
                for expr in args.iter() {
                    args_acc.push(expr.eval(ctx)?);
                }

                fun.body
                    .exec(&args_acc, ctx)
                    .with_opt_span(self.span)?
                    .into()
            }
            ExprKind::Need { request } => {
                let value =
                    request.eval(ctx)?.force(ctx).with_opt_span(self.span)?;
                let target = Target {
                    record: value
                        .expect_record(ctx.resolved)
                        .without_span()?
                        .clone(),
                    module: ctx.module,
                };

                let rule =
                    ctx.scheduler.schedule_target(ctx.resolved, &target)?;
                ctx.outstanding.push(target.clone());
                Deferrable::Deferred {
                    target: target.clone(),
                }
            }
            ExprKind::Record { schema, fields } => {
                let mut values = Vec::with_capacity(fields.len());
                for expr in fields.iter() {
                    // Constructing a record requires concrete values,
                    // we we have t resolve all potentially deferred
                    // values
                    values.push(expr.eval(ctx)?.force(ctx).without_span()?);
                }
                Value::Record(Record {
                    schema: *schema,
                    values,
                })
                .into()
            }
            ExprKind::Unit => Value::Unit.into(),
            ExprKind::String(parts) => {
                let mut s = String::new();
                for part in parts {
                    match part {
                        StringPart::Splice { var, span } => s.push_str(
                            &ctx.read_var(var)
                                .with_span(*span)?
                                .force(ctx)
                                .with_span(*span)?
                                .with_ctx(ctx.resolved)
                                .to_string(),
                        ),
                        StringPart::Lit(cow) => s.push_str(cow),
                    }
                }
                Value::String(s).into()
            }
        })
    }
}

#[derive(Debug)]
pub enum Statement {
    Expr(Expr),
    Let {
        var: Var,
        expr: Expr,
        span: error::Span,
    },
}

impl HashNode for Statement {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("statement");
        match self {
            Statement::Expr(expr) => {
                h.node("expr");
                h.append_to_hash(expr);
            }
            Statement::Let { var, expr, span } => {
                h.node("let");
                h.append_to_hash(var);
                h.append_to_hash(expr);
            }
        }
    }
}

impl Statement {
    fn run<'a>(
        &self,
        ctx: &mut EvalContext<'a>,
    ) -> Result<Deferrable, error::Spanned<Error>> {
        match self {
            Statement::Expr(v) => v.eval(ctx),
            Statement::Let { var, expr, span } => {
                let v = expr.eval(ctx)?;
                ctx.init_var(var, v).with_span(*span)?;
                Ok(Value::Unit.into())
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum SlotState {
    // The analyser should prevent us from reading uninitialised
    // variables, so seeing it is a bug
    Uninitialised,
    /// Needs to be filled in by flushing outstanding deferred
    /// operations, e.g. needed targets
    Value(Deferrable),
}

// Variable Slot
#[derive(Debug, Clone)]
pub struct Slot {
    pub name: Ident,
    pub value: SlotState,
}

#[derive(Debug, Clone, Default)]
pub struct Slots(pub Vec<Slot>);

#[derive(Debug, Default)]
pub struct Block {
    pub statements: Vec<Statement>,
    pub returns_last_value: bool,
    pub slots: Slots,
}

impl HashNode for Block {
    fn hash_node(&self, h: &mut NodeHasher) {
        h.node("block");
        h.append_to_hash(&self.statements);
        h.append_to_hash(self.returns_last_value);
    }
}

impl<'a> Block {
    pub fn run(
        &self,
        ctx: &mut EvalContext<'a>,
    ) -> Result<Deferrable, error::Spanned<Error>> {
        // Create new stack frame

        let mut this = ctx.enter(self.slots.clone());

        let mut result = Value::Unit.into();
        for statement in &self.statements {
            let res = statement.run(&mut this)?;
            if self.returns_last_value {
                result = res;
            }
        }
        Ok(result)
    }
}

#[derive(Debug)]
pub struct Resolved<R = RodeoResolver> {
    pub functions: Functions,
    pub resolver: R,
    pub records: RecordSchemas,
    pub target_types: TargetTypes,
    pub rules: Rules,
    pub modules: Modules,
}

impl<'a, R: lasso::Resolver> Into<DisplayCtx<'a>> for &'a Resolved<R> {
    fn into(self) -> DisplayCtx<'a> {
        DisplayCtx {
            resolved: self.into(),
        }
    }
}

// Reference to a `Resolved` that is polymorphic in the interner
#[derive(Clone, Copy)]
pub struct ResolvedRef<'a> {
    pub functions: &'a Functions,
    pub resolver: &'a dyn lasso::Resolver,
    pub records: &'a RecordSchemas,
    pub target_types: &'a TargetTypes,
    pub rules: &'a Rules,
    pub modules: &'a Modules,
}

impl<'a, R: lasso::Resolver> From<&'a Resolved<R>> for ResolvedRef<'a> {
    fn from(resolved: &'a Resolved<R>) -> Self {
        ResolvedRef {
            functions: &resolved.functions,
            resolver: &resolved.resolver,
            records: &resolved.records,
            target_types: &resolved.target_types,
            rules: &resolved.rules,
            modules: &resolved.modules,
        }
    }
}

impl<'a> Into<DisplayCtx<'a>> for ResolvedRef<'a> {
    fn into(self) -> DisplayCtx<'a> {
        DisplayCtx { resolved: self }
    }
}

// This trait intentionally takes the structure to look up from as a value which
// avoids lifetime issues. ResolvedRef - the main target - is Copy, so this is
// "free"
pub trait Lookup<'a, I> {
    type Output: ?Sized + 'a;

    fn get(self, id: I) -> &'a Self::Output;
}

impl<'a> Lookup<'a, FunId> for ResolvedRef<'a> {
    type Output = Fun;

    fn get(self, id: FunId) -> &'a Self::Output {
        &self.functions[id]
    }
}

impl<'a> Lookup<'a, ModuleId> for ResolvedRef<'a> {
    type Output = Module;

    fn get(self, id: ModuleId) -> &'a Self::Output {
        &self.modules[id]
    }
}

impl<'a> Lookup<'a, RecordId> for ResolvedRef<'a> {
    type Output = RecordSchema;

    fn get(self, id: RecordId) -> &'a Self::Output {
        &self.records[id]
    }
}

impl<'a> Lookup<'a, TargetTypeId> for ResolvedRef<'a> {
    type Output = TargetType;

    fn get(self, id: TargetTypeId) -> &'a Self::Output {
        &self.target_types[id]
    }
}

impl<'a> Lookup<'a, RuleId> for ResolvedRef<'a> {
    type Output = Rule;

    fn get(self, id: RuleId) -> &'a Self::Output {
        &self.rules[id]
    }
}

impl<'a> Lookup<'a, Ident> for ResolvedRef<'a> {
    type Output = str;

    fn get(self, id: Ident) -> &'a Self::Output {
        self.resolver.resolve(&id.0)
    }
}

// impl<'a, R> Into<DisplayCtx<'a, R>> for &'a Resolved<R> {
//     fn into(self) -> DisplayCtx<'a, R> {
//         DisplayCtx { resolved: self }
//     }
// }

pub struct EvalContext<'a> {
    // TODO: constants
    // Stacked list
    pub variables: &'a mut Vec<Slots>,
    pub resolved: ResolvedRef<'a>,
    pub scheduler: &'a mut rule::Scheduler,
    pub dependencies: &'a mut rule::Dependencies,
    pub outstanding: &'a mut Vec<rule::Target>,
    // Current module
    pub module: rule::ModuleId,
}

impl<'a> Into<DisplayCtx<'a>> for &'a EvalContext<'a> {
    fn into(self) -> DisplayCtx<'a> {
        DisplayCtx {
            resolved: self.resolved,
        }
    }
}

impl<'a> EvalContext<'a> {
    pub fn enter(&mut self, frame: Slots) -> EvalContext<'_> {
        self.variables.push(frame);
        EvalContext {
            variables: self.variables, // implicit reborrow for the '_ borrow
            resolved: self.resolved,
            scheduler: self.scheduler,
            dependencies: self.dependencies,
            outstanding: self.outstanding,
            module: self.module,
        }
    }

    pub fn flush_dependencies(&mut self) -> Result<(), Error> {
        // Start a new dependency layer since later dependencies can
        // depend on the current ones (e.g. by reading from files)
        self.dependencies.new_layer();
        for outstanding in std::mem::take(self.outstanding) {
            tracing::trace!("Flushing dependency: {:?}", outstanding);
            self.demand(self.resolved, &outstanding)?;
        }
        Ok(())
    }

    pub fn workdir(&self) -> PathBuf {
        self.scheduler
            .base_dir
            .join(&self.resolved.get(self.module).workdir)
    }

    pub fn demand(
        &mut self,
        resolved: ResolvedRef<'_>,
        target: &Target,
    ) -> Result<TargetResult, Error> {
        let result = self.scheduler.demand(resolved, target)?;
        self.dependencies.add(database::Dependency {
            target: target.clone(),
            trace: result.trace.clone(),
            fast_trace: None, // TODO
            result: result.value.clone(),
        });
        Ok(result)
    }
}

impl<'a> Drop for EvalContext<'a> {
    fn drop(&mut self) {
        self.variables.pop();
    }
}

impl<'a> EvalContext<'a> {
    fn read_var(&mut self, var: &Var) -> Result<Deferrable, Error> {
        // The innermost scope is the *last* one
        let ix = &self.variables.len() - var.nesting - 1;
        let slot = &(&self.variables[ix].0)[var.slot];
        match &slot.value {
            // The analyser should not allow this to happen,
            // presumably this should be a panic instead. TODO: check
            SlotState::Uninitialised => {
                tracing::error!("Uninitialised variable {:?}", var);
                Err(Error::UninitVariable(
                    self.resolved.resolver.resolve(&slot.name.0).to_owned(),
                ))
            }
            SlotState::Value(v) => {
                tracing::trace!("Read variable {:?}, got: {:?}", var, v);
                Ok(v.clone())
            }
        }
    }

    fn init_var(&mut self, var: &Var, val: Deferrable) -> Result<(), Error> {
        // The innermost scope is the *last* one
        let ix = self.variables.len() - var.nesting - 1;

        let slot = &mut (&mut self.variables[ix].0)[var.slot];
        match &slot.value {
            SlotState::Uninitialised => {
                slot.value = SlotState::Value(val);
                Ok(())
            }
            // The analyser should not allow this to happen,
            // presuambly this should be a panic instead. TODO: check
            _ => {
                // Can't use self.resolve because self is already borrowed mutably
                let name = self.resolved.resolver.resolve(&slot.name.0);
                Err(Error::DoubleDeclare(name.to_owned()))
            }
        }
    }

    fn assign_var(&mut self, var: &Var, val: Deferrable) -> Result<(), Error> {
        // The innermost scope is the *last* one
        let ix = &self.variables.len() - var.nesting - 1;
        let slot = &mut (&mut self.variables[ix].0)[var.slot];
        match &slot.value {
            SlotState::Uninitialised => {
                // The analyser should not allow this to happen,
                // presuambly this should be a panic instead. TODO: check

                let name = self.resolved.resolver.resolve(&slot.name.0);
                Err(Error::UninitVariable(name.to_owned()))
            }
            // This intentionally overwrites the deferred state. The
            // deferred target will get forced anyway
            _ => {
                slot.value = SlotState::Value(val);
                Ok(())
            }
        }
    }
}

pub fn builtin_fun_print(interner: &mut Rodeo) -> Fun {
    let print = interner.get_or_intern("print");
    let str = interner.get_or_intern("str");
    Fun {
        name: Ident(print),
        parameters: parameters::Parameters(vec![(
            Ident(str),
            parameters::Parameter {
                default: None,
                span: None,
            },
        )]),
        // Print is observable, so we need to flush effects before we
        // can run it
        barrier: true,
        body: FunBody::Builtin(|ctx, args| match args {
            [v] => {
                println!("{}", v.force(ctx)?.with_ctx(ctx.resolved));
                Ok(Value::Unit)
            }
            // Analyser has checked that number of arguments is correct,
            // so this is unreachable
            _ => unreachable!("builtin print: invalid number of arguments"),
        }),
    }
}

// Debug printing that isnt a barrier, so it gets executed without
// flushing outstanding dependencies
pub fn builtin_fun_print_debug(interner: &mut Rodeo) -> Fun {
    let print = interner.get_or_intern("print_debug");
    let str = interner.get_or_intern("str");
    Fun {
        name: Ident(print),
        parameters: parameters::Parameters(vec![(
            Ident(str),
            parameters::Parameter {
                default: None,
                span: None,
            },
        )]),

        barrier: false,
        body: FunBody::Builtin(|ctx, args| match args {
            [v] => {
                // We *dont* force values here so we can see "under the hood"
                match v {
                    Deferrable::Deferred { target, .. } => {
                        println!(
                            "<deferred: {}>",
                            target.with_ctx(ctx.resolved)
                        );
                    }
                    Deferrable::Immediate(v) => {
                        println!("{}", v.with_ctx(ctx.resolved));
                    }
                }

                Ok(Value::Unit)
            }
            // Analyser has checked that number of arguments is correct,
            // so this is unreachable
            _ => unreachable!("builtin print: invalid number of arguments"),
        }),
    }
}

pub fn builtin_fun_assert_equal(interner: &mut Rodeo) -> Fun {
    let print = interner.get_or_intern("assert_equal");
    let left = interner.get_or_intern("left");
    let right = interner.get_or_intern("right");
    Fun {
        name: Ident(print),
        parameters: parameters::Parameters(vec![
            (
                Ident(left),
                parameters::Parameter {
                    default: None,
                    span: None,
                },
            ),
            (
                Ident(right),
                parameters::Parameter {
                    default: None,
                    span: None,
                },
            ),
        ]),

        // print
        barrier: false,
        body: FunBody::Builtin(|ctx, args| match args {
            [left, right] => {
                let left = left.force(ctx)?;
                let right = right.force(ctx)?;
                if left != right {
                    return Err(Error::AssertionFailed(format!(
                        "{} != {}",
                        left.with_ctx(&*ctx),
                        right.with_ctx(&*ctx)
                    )));
                }
                Ok(Value::Unit)
            }
            // Analyser has checked that number of arguments is correct,
            // so this is unreachable
            _ => unreachable!("builtin print: invalid number of arguments"),
        }),
    }
}

pub fn builtin_fun_write_file(interner: &mut Rodeo) -> Fun {
    let write_file = interner.get_or_intern("write_file");
    let path = interner.get_or_intern("path");
    let val = interner.get_or_intern("val");
    let append = interner.get_or_intern("append");
    Fun {
        name: Ident(write_file),
        parameters: parameters::Parameters(vec![
            (
                Ident(path),
                parameters::Parameter {
                    default: None,
                    span: None,
                },
            ),
            (
                Ident(val),
                parameters::Parameter {
                    default: None,
                    span: None,
                },
            ),
            (
                Ident(append),
                parameters::Parameter {
                    default: Some(Value::Bool(false)),
                    span: None,
                },
            ),
        ]),

        barrier: true,
        body: FunBody::Builtin(|ctx, args| match args {
            [path, val, append] => {
                let path = path.force(ctx)?;
                let path = path.expect_string(ctx.resolved)?;
                let real_path = ctx.workdir().join(path);
                let val = val.force(ctx)?;
                let append = append.force(ctx)?.expect_bool(ctx.resolved)?;

                let mut opts = std::fs::OpenOptions::new();

                tracing::debug!(
                    "builting write_file: Writing to path {}",
                    real_path.to_str().unwrap_or("Can't display path")
                );

                opts.create(true).write(true);
                if append {
                    opts.append(true);
                } else {
                    opts.truncate(true);
                }
                let mut file = opts.open(real_path)?;

                write!(file, "{}", &val.with_ctx(ctx.resolved))?;

                Ok(Value::Unit)
            }
            // Analyser has checked that number of arguments is correct,
            // so this is unreachable
            _ => unreachable!(
                "builtin fun_write_file: invalid number of arguments"
            ),
        }),
    }
}

// Read contents of path as a string, max 128kB
pub fn builtin_fun_read_file(interner: &mut Rodeo) -> Fun {
    let write_file = interner.get_or_intern("read_file");
    let path = interner.get_or_intern("path");
    let max_size = interner.get_or_intern("max_len");
    Fun {
        name: Ident(write_file),
        parameters: parameters::Parameters(vec![
            (
                Ident(path),
                parameters::Parameter {
                    default: None,
                    span: None,
                },
            ),
            (
                Ident(path),
                parameters::Parameter {
                    default: Some(Value::Int(128 * 1024)),
                    span: None,
                },
            ),
        ]),

        barrier: true,
        body: FunBody::Builtin(|ctx, args| match args {
            [path, max_size] => {
                let path = path.force(ctx)?;
                let path = path.expect_string(ctx.resolved)?;
                let real_path = ctx.workdir().join(path);
                let max_size = max_size.force(ctx)?.expect_int(ctx.resolved)?;

                tracing::debug!(
                    "builting read_file: Reading from path {}",
                    real_path.to_str().unwrap_or("Can't display path")
                );
                let file = std::fs::File::open(&real_path)?;
                if file.metadata()?.len() > max_size as u64 {
                    Err(Error::TooLarge(
                        real_path
                            .to_str()
                            .unwrap_or("<can't print path>")
                            .to_owned(),
                    ))?
                }
                let mut buf: Vec<u8> = Vec::new();
                file.take(max_size as u64 + 1).read_to_end(&mut buf)?;

                if buf.len() > max_size as usize {
                    Err(Error::TooLarge(
                        real_path
                            .to_str()
                            .unwrap_or("<can't print path>")
                            .to_owned(),
                    ))?
                }

                Ok(Value::String(String::from_utf8(buf)?))
            }
            // Analyser has checked that number of arguments is correct,
            // so this is unreachable
            _ => unreachable!(
                "builtin fun_write_read: invalid number of arguments"
            ),
        }),
    }
}

pub fn builtin_functions(interner: &mut Rodeo) -> Functions {
    Functions(vec![
        builtin_fun_print(interner),
        builtin_fun_print_debug(interner),
        builtin_fun_assert_equal(interner),
        builtin_fun_write_file(interner),
        builtin_fun_read_file(interner),
    ])
}
