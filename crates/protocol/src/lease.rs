use chrono::{DateTime, Duration, Utc};

/// Lease timestamps for a running workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseWindow {
    pub started_at: DateTime<Utc>,
    pub stop_at: DateTime<Utc>,
    pub hard_end: DateTime<Utc>,
}

/// Computes the initial lease when a workspace starts.
pub fn compute_initial_lease(
    now: DateTime<Utc>,
    default_lease_minutes: u32,
    max_lease_minutes: u32,
) -> LeaseWindow {
    let default_clamped = default_lease_minutes.min(max_lease_minutes);
    LeaseWindow {
        started_at: now,
        stop_at: now + Duration::minutes(i64::from(default_clamped)),
        hard_end: now + Duration::minutes(i64::from(max_lease_minutes)),
    }
}

/// Extends `stop_at` during an active tunnel heartbeat without ever shortening
/// an existing lease or exceeding `hard_end`:
/// `min(hard_end, max(current_stop_at, now + extension_minutes))`.
pub fn compute_heartbeat_stop_at(
    now: DateTime<Utc>,
    current_stop_at: DateTime<Utc>,
    hard_end: DateTime<Utc>,
    extension_minutes: u32,
) -> DateTime<Utc> {
    let candidate = current_stop_at.max(now + Duration::minutes(i64::from(extension_minutes)));
    candidate.min(hard_end)
}

/// Computes an intentional user-initiated `ws extend` lease update, advancing
/// `hard_end` up to `now + max_lease_minutes` and `stop_at` by `requested_minutes`
/// (never shortening an existing lease).
pub fn compute_explicit_extend(
    now: DateTime<Utc>,
    current_stop_at: DateTime<Utc>,
    current_hard_end: DateTime<Utc>,
    requested_minutes: u32,
    max_lease_minutes: u32,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let new_hard_end = current_hard_end.max(now + Duration::minutes(i64::from(max_lease_minutes)));
    let step = requested_minutes.min(max_lease_minutes);
    let new_stop_at = current_stop_at
        .max(now + Duration::minutes(i64::from(step)))
        .min(new_hard_end);
    (new_stop_at, new_hard_end)
}

/// Opaque SSH host alias derived strictly from the immutable workspace ID (never user-supplied name).
pub fn workspace_host_alias(workspace_id: &str) -> String {
    format!("adb-{workspace_id}")
}

/// Per-workspace, per-generation SSH user certificate principal.
/// Ensures a valid cert for one workspace/generation cannot authenticate to any other pod.
pub fn workspace_ssh_principal(workspace_id: &str, generation: u64) -> String {
    format!("ws-{workspace_id}-g{generation}")
}

/// Validates a user-friendly workspace name (`1..=32` lowercase alphanumeric + hyphen).
pub fn is_valid_workspace_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validates an opaque workspace ID (`8..=24` lowercase alphanumeric).
pub fn is_valid_workspace_id(id: &str) -> bool {
    (8..=24).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_never_shortens_lease_and_respects_hard_end() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let lease = compute_initial_lease(t0, 120, 480);

        // Minute 1 heartbeat (+30m) must NOT shorten the 120m lease to 31m!
        let t1 = t0 + Duration::minutes(1);
        let s1 = compute_heartbeat_stop_at(t1, lease.stop_at, lease.hard_end, 30);
        assert_eq!(s1, lease.stop_at);

        // Minute 105 heartbeat (+30m) extends past original 120m to 135m.
        let t2 = t0 + Duration::minutes(105);
        let s2 = compute_heartbeat_stop_at(t2, s1, lease.hard_end, 30);
        assert_eq!(s2, t0 + Duration::minutes(135));

        // Minute 470 heartbeat (+30m) clamps at hard_end (480m).
        let t3 = t0 + Duration::minutes(470);
        let s3 = compute_heartbeat_stop_at(t3, s2, lease.hard_end, 30);
        assert_eq!(s3, lease.hard_end);
    }

    #[test]
    fn explicit_extend_advances_hard_end() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let lease = compute_initial_lease(t0, 120, 480);
        let t_late = t0 + Duration::minutes(420);
        let (stop, hard) = compute_explicit_extend(t_late, lease.stop_at, lease.hard_end, 120, 480);
        assert_eq!(stop, t_late + Duration::minutes(120));
        assert_eq!(hard, t_late + Duration::minutes(480));
    }

    #[test]
    fn principal_and_alias_are_scoped_and_safe() {
        assert_eq!(workspace_host_alias("01j9x7k2ab"), "adb-01j9x7k2ab");
        assert_eq!(workspace_ssh_principal("01j9x7k2ab", 3), "ws-01j9x7k2ab-g3");
        assert!(is_valid_workspace_name("bond-prices"));
        assert!(!is_valid_workspace_name("../bad"));
        assert!(!is_valid_workspace_name("UPPER"));
    }
}
