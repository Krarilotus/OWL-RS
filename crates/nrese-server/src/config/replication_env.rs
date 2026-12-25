use std::time::Duration;

use anyhow::{Result, bail};

use super::settings;
use super::source::ConfigSource;
use crate::replication::{ReplicationConfig, ReplicationMode};

/// `replication.*`: a replica needs its primary.
pub(super) fn parse_replication_config(source: &dyn ConfigSource) -> Result<ReplicationConfig> {
    let mode = settings::REPLICATION_MODE.read_choice(
        source,
        &[
            ReplicationMode::Off,
            ReplicationMode::Primary,
            ReplicationMode::Replica,
        ],
    )?;
    let primary = settings::REPLICATION_PRIMARY.read_optional_trimmed(source);
    if mode == ReplicationMode::Replica && primary.is_none() {
        bail!(
            "replication.mode = \"replica\" needs replication.primary ({})",
            settings::REPLICATION_PRIMARY.env
        );
    }
    Ok(ReplicationConfig {
        mode,
        primary,
        token: settings::REPLICATION_TOKEN.read_optional_non_blank(source),
        poll: Duration::from_millis(settings::REPLICATION_POLL_MS.read_duration_ms(source)?),
        batch_bytes: settings::REPLICATION_BATCH_BYTES.read_bytes(source)?,
        round_timeout: settings::REPLICATION_ROUND_TIMEOUT_MS.read_duration_limit(source)?,
        image_timeout: settings::REPLICATION_IMAGE_TIMEOUT_MS.read_duration_limit(source)?,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::source::KeyValueSource;
    use super::*;

    /// `replication.round_timeout` (5 minutes unless set) and `replication.image_timeout`
    /// (an hour unless set): a duration, or `0` or `unlimited` for no limit.
    #[test]
    fn a_log_round_and_an_image_take_their_configured_time() {
        let limits = |name: &str, value: Option<&str>| {
            let mut source = KeyValueSource::default();
            if let Some(value) = value {
                source.insert(name, value);
            }
            parse_replication_config(&source)
                .map(|config| (config.round_timeout, config.image_timeout))
        };
        let (round, image) = (
            settings::REPLICATION_ROUND_TIMEOUT_MS.env,
            settings::REPLICATION_IMAGE_TIMEOUT_MS.env,
        );
        let (five_minutes, an_hour) = (Duration::from_secs(300), Duration::from_secs(3600));
        assert_eq!(
            limits(round, None).unwrap(),
            (Some(five_minutes), Some(an_hour))
        );
        assert_eq!(
            limits(round, Some("20min")).unwrap(),
            (Some(Duration::from_secs(1200)), Some(an_hour))
        );
        assert_eq!(
            limits(image, Some("3h")).unwrap(),
            (Some(five_minutes), Some(Duration::from_secs(3 * 3600)))
        );
        for none in ["0", "unlimited"] {
            assert_eq!(limits(round, Some(none)).unwrap().0, None, "{none}");
            assert_eq!(limits(image, Some(none)).unwrap().1, None, "{none}");
        }
        assert!(limits(round, Some("soon")).is_err());
    }

    /// A positive limit below one millisecond is refused, naming the setting, never read
    /// as none (the rule of `units::parse_duration_ms`, reached through replication's
    /// settings). `1ms` stays finite. Every row is checked.
    #[test]
    fn a_replication_limit_below_a_millisecond_is_refused() {
        let mut wrong = Vec::new();
        for name in [
            settings::REPLICATION_ROUND_TIMEOUT_MS.env,
            settings::REPLICATION_IMAGE_TIMEOUT_MS.env,
        ] {
            for value in ["0.1ms", "0.0001s"] {
                let mut source = KeyValueSource::default();
                source.insert(name, value);
                match parse_replication_config(&source) {
                    Ok(config) => wrong.push(format!(
                        "{name}={value}: round {:?}, image {:?}",
                        config.round_timeout, config.image_timeout
                    )),
                    Err(error) if !format!("{error:#}").contains(name) => {
                        wrong.push(format!("{name}={value}: {error:#} doesn't name it"));
                    }
                    Err(_) => {}
                }
            }
            let mut source = KeyValueSource::default();
            source.insert(name, "1ms");
            let config = parse_replication_config(&source);
            let read = config.as_ref().map(|c| (c.round_timeout, c.image_timeout));
            let one = Some(Duration::from_millis(1));
            let expected = match name {
                n if n == settings::REPLICATION_ROUND_TIMEOUT_MS.env => read.ok().map(|(r, _)| r),
                _ => read.ok().map(|(_, i)| i),
            };
            if expected != Some(one) {
                wrong.push(format!("{name}=1ms: {read:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
