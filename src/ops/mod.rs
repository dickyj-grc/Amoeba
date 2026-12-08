//! Operator tasks run from `amoeba-admin`: encrypted backups of the state
//! directory, a configuration health check, and safe upgrades.

pub mod backup;
pub mod check_config;
pub mod doctor;
pub mod upgrade;
