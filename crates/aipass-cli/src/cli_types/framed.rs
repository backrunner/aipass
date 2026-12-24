use clap::{ArgMatches, Args, Command, Error, FromArgMatches, Subcommand};
use std::ops::{Deref, DerefMut};

/// Isolates large derived Clap builders and parsed values into their own heap
/// allocation and non-inlined stack frames so unoptimized debug builds fit
/// comfortably within the 1 MiB Windows main-thread stack.
#[repr(transparent)]
pub struct Framed<T>(pub Box<T>);

impl<T> Deref for Framed<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Framed<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T: FromArgMatches> FromArgMatches for Framed<T> {
    #[inline(never)]
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, Error> {
        T::from_arg_matches(matches).map(|v| Self(Box::new(v)))
    }

    #[inline(never)]
    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), Error> {
        self.0.update_from_arg_matches(matches)
    }
}

impl<T: Args> Args for Framed<T> {
    #[inline(never)]
    fn group_id() -> Option<clap::Id> {
        T::group_id()
    }

    #[inline(never)]
    fn augment_args(cmd: Command) -> Command {
        T::augment_args(cmd)
    }

    #[inline(never)]
    fn augment_args_for_update(cmd: Command) -> Command {
        T::augment_args_for_update(cmd)
    }
}

impl<T: Subcommand> Subcommand for Framed<T> {
    #[inline(never)]
    fn augment_subcommands(cmd: Command) -> Command {
        T::augment_subcommands(cmd)
    }

    #[inline(never)]
    fn augment_subcommands_for_update(cmd: Command) -> Command {
        T::augment_subcommands_for_update(cmd)
    }

    #[inline(never)]
    fn has_subcommand(name: &str) -> bool {
        T::has_subcommand(name)
    }
}
