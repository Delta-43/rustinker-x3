//! The firmware: starts from app1, shows Home and works from the buttons. On
//! USB serial it prints a status line and takes commands (`help` lists them).
//! `app` is where it starts.
#![no_std]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
extern crate std;

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod app;
#[cfg(target_os = "none")]
mod boot;
#[cfg(target_os = "none")]
mod buttons;
#[cfg(target_os = "none")]
mod capture;
#[cfg(target_os = "none")]
mod decks;
#[cfg(target_os = "none")]
mod epd;
#[cfg(target_os = "none")]
mod home;
#[cfg(target_os = "none")]
mod library;
#[cfg(target_os = "none")]
mod menu;
#[cfg(target_os = "none")]
mod power;
#[cfg(target_os = "none")]
mod reader;
#[cfg(target_os = "none")]
mod receive;
#[cfg(target_os = "none")]
mod rtc;
#[cfg(target_os = "none")]
mod sd;
#[cfg(target_os = "none")]
mod serial;
#[cfg(target_os = "none")]
mod setup;
#[cfg(target_os = "none")]
mod sleep;
#[cfg(target_os = "none")]
mod stack;
#[cfg(target_os = "none")]
mod tls;
#[cfg(target_os = "none")]
mod tokens;
#[cfg(target_os = "none")]
mod wifi;

#[cfg(target_os = "none")]
use app::{Device, ensure_epd, switch_firmware};
#[cfg(target_os = "none")]
use reader::reader_style;
#[cfg(target_os = "none")]
use sleep::deep_sleep;
