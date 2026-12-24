//! Times and amounts for people.

use std::time::Duration;

use crate::model::state::Ended;

/// A time for people. Tenths only for what does not change any more.
pub fn duration(time: Duration, tenths: bool) -> String {
    let seconds = time.as_secs();
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, s) if tenths && s < 10 => format!("{:.1}s", time.as_secs_f64()),
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m{s:02}s"),
        (h, m, _) => format!("{h}h{m:02}m"),
    }
}

/// 950, 5.1k, 128k, 1.5M. Rounded down.
pub fn short(count: u64) -> String {
    let (unit, name) = match count {
        0..1000 => return count.to_string(),
        1000..1_000_000 => (1000, 'k'),
        _ => (1_000_000, 'M'),
    };
    let tenth = count / (unit / 10) % 10;
    match count / unit {
        whole @ 0..100 if tenth > 0 => format!("{whole}.{tenth}{name}"),
        whole => format!("{whole}{name}"),
    }
}

/// How much of all this is, 0 if there is nothing.
pub fn percent(part: u64, all: u64) -> u128 {
    (u128::from(part) * 100)
        .checked_div(u128::from(all))
        .unwrap_or(0)
}

/// What a turn took, on one line, with this between the parts. The currency comes from the agent.
pub fn summary(ended: &Ended, dot: &str) -> String {
    let mut parts = vec![duration(ended.time, true)];
    match ended.tools {
        0 => {}
        1 => parts.push("1 tool".into()),
        n => parts.push(format!("{n} tools")),
    }
    if let Some(tokens) = &ended.tokens {
        let read = tokens.total.saturating_sub(tokens.written);
        parts.push(format!(
            "{} tokens ({} in, {} out)",
            short(tokens.total),
            short(read),
            short(tokens.written)
        ));
    }
    if let Some(cost) = &ended.cost {
        parts.push(format!("{:.2} {}", cost.amount, cost.currency));
    }
    if let Some(used) = ended.used {
        let mut context = format!("context {}", short(used));
        if let Some(size @ 1..) = ended.size {
            context.push_str(&format!(" of {} ({}%)", short(size), percent(used, size)));
        }
        // At the start all of it is new.
        let before = ended.before.filter(|before| *before > 0);
        if let Some(grown @ 1..) = before.and_then(|before| used.checked_sub(before)) {
            context.push_str(&format!(", +{}", short(grown)));
        }
        parts.push(context);
    }
    parts.join(&format!(" {dot} "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Tokens;

    #[test]
    fn short_numbers() {
        for (count, expected) in [
            (0, "0"),
            (999, "999"),
            (1000, "1k"),
            (5069, "5k"),
            (5199, "5.1k"),
            (99_950, "99.9k"),
            (128_500, "128k"),
            (1_500_000, "1.5M"),
        ] {
            assert_eq!(short(count), expected);
        }
        assert_eq!(percent(u64::MAX, u64::MAX), 100);
        assert_eq!(percent(1, 0), 0);
    }

    #[test]
    fn the_end_of_a_turn() {
        let mut ended = Ended {
            time: Duration::from_millis(2100),
            tools: 0,
            tokens: None,
            cost: None,
            before: None,
            used: None,
            size: None,
        };
        assert_eq!(summary(&ended, "·"), "2.1s");
        ended.tools = 2;
        ended.tokens = Some(Tokens {
            total: 9972,
            written: 180,
        });
        ended.before = Some(4800);
        ended.used = Some(5100);
        ended.size = Some(200_000);
        let all =
            "2.1s · 2 tools · 9.9k tokens (9.7k in, 180 out) · context 5.1k of 200k (2%), +300";
        assert_eq!(summary(&ended, "·"), all);
        assert!(summary(&ended, "-").is_ascii());
        // It was made smaller.
        ended.before = Some(6000);
        assert!(summary(&ended, "·").ends_with("(2%)"));
    }
}
