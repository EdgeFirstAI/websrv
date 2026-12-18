// Copyright 2025 Au-Zone Technologies Inc.
// SPDX-License-Identifier: Apache-2.0

//! Systemd service management handlers.
//!
//! Provides endpoints for:
//! - Getting service status
//! - Starting/stopping services
//! - Enabling/disabling services

use axum::extract::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use log::{debug, error};
use percent_encoding::percent_decode;
use serde::Deserialize;
use serde_json::{json, Value};
use std::process::Command;

// ============================================================================
// Types
// ============================================================================

/// Service action request
#[derive(Deserialize)]
pub struct ServiceAction {
    pub service: String,
    pub action: String,
}

// ============================================================================
// Service Name Resolution
// ============================================================================

const EDGEFIRST_PREFIX: &str = "edgefirst-";

/// Return the alternate service name by toggling the `edgefirst-` prefix.
fn alternate_name(name: &str) -> String {
    if let Some(short) = name.strip_prefix(EDGEFIRST_PREFIX) {
        short.to_string()
    } else {
        format!("{}{}", EDGEFIRST_PREFIX, name)
    }
}

/// Resolve a service name to whichever systemd unit actually exists.
///
/// Tries the given name first; if systemctl reports it as not loaded
/// (i.e. the unit file is missing), tries the alternate name with or
/// without the `edgefirst-` prefix. Returns the name that resolved.
pub fn resolve_service_name(name: &str) -> String {
    // Check if the primary name has a loaded unit
    if is_unit_loaded(name) {
        return name.to_string();
    }

    let alt = alternate_name(name);
    if is_unit_loaded(&alt) {
        debug!("Service '{}' not found, using '{}'", name, alt);
        return alt;
    }

    // Neither found — return original so callers get the expected error
    name.to_string()
}

/// Check whether systemd knows about a unit (i.e. its unit file exists).
fn is_unit_loaded(name: &str) -> bool {
    let output = Command::new("systemctl")
        .arg("show")
        .arg("--property=LoadState")
        .arg(name)
        .output();

    match output {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            // LoadState=loaded means the unit file exists
            stdout.trim() == "LoadState=loaded"
        }
        Err(_) => false,
    }
}

// ============================================================================
// Unit States
// ============================================================================

/// State of a systemd unit as `systemctl show` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct UnitState {
    load: String,
    active: String,
    unit_file: String,
}

/// Parses the output of `systemctl show` for several units into one state per
/// unit, in the order reported.
fn parse_unit_states(output: &str) -> Vec<UnitState> {
    output
        .split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            let mut state = UnitState::default();
            for line in block.lines() {
                match line.split_once('=') {
                    Some(("LoadState", value)) => state.load = value.to_string(),
                    Some(("ActiveState", value)) => state.active = value.to_string(),
                    Some(("UnitFileState", value)) => state.unit_file = value.to_string(),
                    _ => {}
                }
            }
            state
        })
        .collect()
}

/// Returns true if `name` is matched by systemd to exactly one unit, in the
/// position it is given.
fn is_plain_unit_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':'))
}

/// Queries the states of `names` with one `systemctl` process.
///
/// Returns the states reported, or `None` if `systemctl` cannot be run.
fn unit_states(names: &[String]) -> Option<Vec<UnitState>> {
    let output = Command::new("systemctl")
        .arg("show")
        .arg("--property=LoadState,ActiveState,UnitFileState")
        .arg("--")
        .args(names)
        .output()
        .ok()?;
    Some(parse_unit_states(&String::from_utf8_lossy(&output.stdout)))
}

/// Queries the state of the one unit matched by `name`.
///
/// Returns the state of a unit that is not loaded if `name` does not match
/// exactly one unit, or `None` if `systemctl` cannot be run.
fn unit_state(name: &String) -> Option<UnitState> {
    let mut states = unit_states(std::slice::from_ref(name))?;
    Some(if states.len() == 1 {
        states.remove(0)
    } else {
        UnitState::default()
    })
}

/// Returns the status and enablement to report for a service from the state
/// of the unit under its own name and under its alternate name.
fn service_report(primary: &UnitState, alternate: &UnitState) -> (&'static str, &'static str) {
    let unit = if primary.load != "loaded" && alternate.load == "loaded" {
        alternate
    } else {
        primary
    };
    let status = if unit.active == "active" {
        "running"
    } else {
        "not running"
    };
    let enabled = match unit.unit_file.as_str() {
        "enabled" => "enabled",
        "disabled" => "disabled",
        _ => "unknown",
    };
    (status, enabled)
}

/// Queries the state of each of `names`, in order, with one `systemctl`
/// process when every name is plain.
///
/// Returns `None` if `systemctl` cannot be run.
fn states_of(names: &[String]) -> Option<Vec<UnitState>> {
    if names.is_empty() {
        return Some(Vec::new());
    }
    if names.iter().all(|name| is_plain_unit_name(name)) {
        let states = unit_states(names)?;
        if states.len() == names.len() {
            return Some(states);
        }
    }
    names.iter().map(unit_state).collect()
}

/// Returns the status and enablement of each of `services`, in order.
///
/// The alternate name is queried only for a service with no unit loaded
/// under its own name.
fn service_reports(services: &[String]) -> Vec<(&'static str, &'static str)> {
    let unknown = || vec![("unknown", "unknown"); services.len()];
    let Some(primaries) = states_of(services) else {
        return unknown();
    };
    let alternate_names: Vec<String> = services
        .iter()
        .zip(&primaries)
        .filter(|(_, primary)| primary.load != "loaded")
        .map(|(service, _)| alternate_name(service))
        .collect();
    let Some(alternates) = states_of(&alternate_names) else {
        return unknown();
    };
    let mut alternates = alternates.into_iter();
    primaries
        .iter()
        .map(|primary| {
            let alternate = if primary.load == "loaded" {
                UnitState::default()
            } else {
                alternates.next().unwrap_or_default()
            };
            service_report(primary, &alternate)
        })
        .collect()
}

// ============================================================================
// Handlers
// ============================================================================

/// Get status of all requested services
pub async fn get_all_services(Json(params): Json<Value>) -> impl IntoResponse {
    let services = match params["services"].as_array() {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect::<Vec<String>>(),
        None => Vec::new(),
    };
    let services: Vec<String> = services
        .iter()
        .map(|service| {
            percent_decode(service.as_bytes())
                .decode_utf8_lossy()
                .to_string()
        })
        .collect();
    let queried = services.clone();
    let reports = tokio::task::spawn_blocking(move || service_reports(&queried))
        .await
        .unwrap_or_else(|_| vec![("unknown", "unknown"); services.len()]);
    let service_statuses: Vec<Value> = services
        .iter()
        .zip(reports)
        .map(|(service, (status, enabled))| {
            json!({
                "service": service,
                "status": status,
                "enabled": enabled,
            })
        })
        .collect();
    Json(service_statuses).into_response()
}

/// Update a service (start, stop, enable, disable)
pub async fn update_service(Json(params): Json<ServiceAction>) -> impl IntoResponse {
    let service_name = resolve_service_name(&params.service);
    let action = &params.action;

    let mut command = Command::new("sudo");
    command.arg("systemctl");

    match action.as_str() {
        "start" => command.arg("start").arg(&service_name),
        "stop" => command.arg("stop").arg(&service_name),
        "enable" => command.arg("enable").arg(&service_name),
        "disable" => command.arg("disable").arg(&service_name),
        _ => return (StatusCode::BAD_REQUEST, "Invalid action").into_response(),
    };

    debug!("Executing: sudo systemctl {} {}", action, service_name);

    match command.status() {
        Ok(status) if status.success() => (
            StatusCode::OK,
            format!("Service '{}' {}d successfully.", service_name, action),
        )
            .into_response(),
        Ok(status) => {
            let error_message = format!(
                "Failed to {} service '{}': {:?}",
                action, service_name, status
            );
            error!("{}", error_message);
            (StatusCode::INTERNAL_SERVER_ERROR, error_message).into_response()
        }
        Err(e) => {
            let error_message = format!(
                "Failed to run systemctl {} {}: {:?}",
                action, service_name, e
            );
            error!("{}", error_message);
            (StatusCode::INTERNAL_SERVER_ERROR, error_message).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_service_action_deserialization() {
        let json = r#"{"service":"recorder","action":"start"}"#;
        let action: ServiceAction = serde_json::from_str(json).expect("Failed to deserialize");

        assert_eq!(action.service, "recorder");
        assert_eq!(action.action, "start");
    }

    #[test]
    fn test_valid_actions() {
        let valid_actions = vec!["start", "stop", "enable", "disable"];

        for action in valid_actions {
            // Just verify these are valid string values
            assert!(!action.is_empty());
        }
    }

    #[test]
    fn test_alternate_name_adds_prefix() {
        assert_eq!(alternate_name("recorder"), "edgefirst-recorder");
        assert_eq!(alternate_name("camera"), "edgefirst-camera");
    }

    #[test]
    fn test_alternate_name_strips_prefix() {
        assert_eq!(alternate_name("edgefirst-recorder"), "recorder");
        assert_eq!(alternate_name("edgefirst-camera"), "camera");
    }

    fn state(load: &str, active: &str, unit_file: &str) -> UnitState {
        UnitState {
            load: load.to_string(),
            active: active.to_string(),
            unit_file: unit_file.to_string(),
        }
    }

    #[test]
    fn unit_states_are_parsed_in_the_order_reported() {
        let output = "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n\n\
                      LoadState=not-found\nActiveState=inactive\nUnitFileState=\n\n\
                      UnitFileState=disabled\nActiveState=inactive\nLoadState=loaded\n";

        assert_eq!(
            parse_unit_states(output),
            [
                state("loaded", "active", "enabled"),
                state("not-found", "inactive", ""),
                state("loaded", "inactive", "disabled"),
            ]
        );
    }

    #[test]
    fn no_output_parses_to_no_unit_states() {
        assert_eq!(parse_unit_states(""), []);
    }

    #[test]
    fn a_running_enabled_service_is_reported_from_its_own_name() {
        let report = service_report(
            &state("loaded", "active", "enabled"),
            &state("not-found", "inactive", ""),
        );

        assert_eq!(report, ("running", "enabled"));
    }

    #[test]
    fn a_service_missing_under_its_own_name_is_reported_from_its_alternate_name() {
        let report = service_report(
            &state("not-found", "inactive", ""),
            &state("loaded", "active", "disabled"),
        );

        assert_eq!(report, ("running", "disabled"));
    }

    #[test]
    fn a_service_missing_under_both_names_is_not_running_with_unknown_enablement() {
        let report = service_report(
            &state("not-found", "inactive", ""),
            &state("not-found", "inactive", ""),
        );

        assert_eq!(report, ("not running", "unknown"));
    }

    #[test]
    fn a_static_unit_has_unknown_enablement() {
        let report = service_report(
            &state("loaded", "failed", "static"),
            &state("not-found", "inactive", ""),
        );

        assert_eq!(report, ("not running", "unknown"));
    }

    #[test]
    fn only_plain_unit_names_are_queried_together() {
        assert!(is_plain_unit_name("camera"));
        assert!(is_plain_unit_name("edgefirst-camera"));
        assert!(is_plain_unit_name("getty@tty1.service"));
        assert!(!is_plain_unit_name("cam*"));
        assert!(!is_plain_unit_name("a b"));
        assert!(!is_plain_unit_name(""));
        assert!(!is_plain_unit_name("-camera"));
    }

    #[test]
    fn test_alternate_name_roundtrip() {
        let original = "model";
        let prefixed = alternate_name(original);
        assert_eq!(prefixed, "edgefirst-model");
        assert_eq!(alternate_name(&prefixed), original);
    }
}
