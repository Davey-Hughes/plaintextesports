//! Route page components, one module per page.

pub(crate) mod about;
pub(crate) mod event;
pub(crate) mod home;
pub(crate) mod match_detail;
mod mlb_player;
mod nba_player;
mod nfl_player;
mod nhl_player;
pub(crate) mod notifications;
pub(crate) mod player;
mod season_stats;
mod soccer_player;
pub(crate) mod team;

pub(crate) use about::*;
pub(crate) use event::*;
pub(crate) use home::*;
pub(crate) use match_detail::*;
pub(crate) use notifications::*;
pub(crate) use player::*;
pub(crate) use team::*;
