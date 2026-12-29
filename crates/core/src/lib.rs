//! Allocation-free host and device logic. No hardware drivers.
#![no_std]
#![forbid(unsafe_code)]

pub mod battery;
pub mod bitmap;
pub mod buttons;
pub mod decks;
pub mod dhcp;
pub mod dns;
#[cfg(feature = "fat")]
pub mod fat;
pub mod font;
pub mod gui;
pub mod library;
pub mod otadata;
pub mod panel;
pub mod reader;
pub mod receive;
pub mod rtc;
pub mod screens;
pub mod setup;
pub mod storage;
pub mod tally;
pub mod thumb;
pub mod token;
pub mod window;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Invalid,
    TooLarge,
    BufferTooSmall,
    Storage,
    Corrupt,
}
