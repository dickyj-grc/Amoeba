//! Container lifecycle management: cold-boot, cooldown, scale-to-zero.

pub mod address;
pub mod apple_container;
pub mod compose;
pub mod container;
pub mod docker_container;
pub mod driver;
pub mod jobs;
pub mod leaver;
pub mod names;
pub mod reaper;
pub mod sandbox;
pub mod subnet;
pub mod tasks;
