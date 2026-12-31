//! Reusable UI components shared across pages.

pub(crate) mod boxscore;
pub(crate) mod calendar;
pub(crate) mod footer;
pub(crate) mod header;
pub(crate) mod schedule;
mod search;
pub(crate) mod standings;
pub(crate) mod subscribe;
pub(crate) mod tft_extra;
pub(crate) mod toggles;

pub(crate) use boxscore::*;
pub(crate) use calendar::*;
pub(crate) use footer::*;
pub(crate) use header::*;
pub(crate) use schedule::*;
pub(crate) use search::Search;
pub(crate) use standings::*;
pub(crate) use subscribe::*;
pub(crate) use tft_extra::*;
pub(crate) use toggles::*;
