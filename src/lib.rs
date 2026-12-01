//! doorstep: a dashboard and carrier-tracking poller for the parcel
//! artifacts mailsift extracts from email.
//!
//! mailsift watches your mail and files each parcel it recognises as
//! `<parcels_dir>/<tracking-number>.json`. That record is only as
//! fresh as the last email the carrier sent. doorstep serves an
//! overview of those records over HTTP and keeps them current by
//! polling the carriers' own tracking APIs, merging what it learns
//! back into the same files.

pub mod call_stats;
pub mod carriers;
pub mod config;
pub mod geocode;
pub mod metrics;
pub mod notify;
pub mod parcel;
pub mod poller;
pub mod receipts;
pub mod settings;
pub mod stats;
pub mod store;
pub mod tracking_url;
pub mod web;
