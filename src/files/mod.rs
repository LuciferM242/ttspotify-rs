//! Audio that belongs to no service: a link, a file on the bot's device, a
//! radio stream, or a file uploaded to the bot's TeamTalk channel.

pub mod adts;
pub mod channel;
pub mod growing;
pub mod icy;
pub mod local;
pub mod player;
pub mod playlist;
pub mod resolve;
pub mod sniff;
pub mod types;
pub mod web;
