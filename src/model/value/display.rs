use std::fmt;

use crate::model::eval::ResolvedRef;

#[derive(Clone, Copy)]
pub struct DisplayCtx<'a> {
    pub resolved: ResolvedRef<'a>,
}

pub struct WithCtx<'a, T: ?Sized>(&'a T, DisplayCtx<'a>);

// Display with Ctx
///////////////////

// Things that can be displayed given the context
pub trait DisplayWith {
    fn fmt<'a>(
        &self,
        f: &mut fmt::Formatter<'_>,
        resolved: ResolvedRef<'a>,
    ) -> fmt::Result;
}

impl<T> fmt::Display for WithCtx<'_, T>
where
    T: DisplayWith + ?Sized,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f, self.1.resolved)
    }
}

pub trait WithDisplayCtxExt {
    fn with_ctx<'a>(
        &'a self,
        ctx: impl Into<DisplayCtx<'a>>,
    ) -> WithCtx<'a, Self> {
        WithCtx(self, ctx.into())
    }
}

impl<T: ?Sized> WithDisplayCtxExt for T {}

// Debug with Ctx
/////////////////

// Things that can be Debug-displayed given the context
pub trait DebugWith {
    fn fmt<'a>(
        &self,
        f: &mut fmt::Formatter<'_>,
        resolved: ResolvedRef<'a>,
    ) -> fmt::Result;
}

impl<T> fmt::Debug for WithCtx<'_, T>
where
    T: DebugWith + ?Sized,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f, self.1.resolved)
    }
}
