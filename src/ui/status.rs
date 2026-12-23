//! The last row of the screen.

use std::path::Path;
use std::time::Instant;

use super::duration;
use super::line::{Color, Line, Look, Style};
use super::sanitize::SafeText;
use super::text;
use crate::model::state::{Activity, State};

/// Draw the status line. The message is shown for a short time only.
pub fn draw(
    state: &State,
    now: Instant,
    message: Option<&str>,
    mouse: bool,
    width: usize,
    look: Look,
) -> String {
    let mut line = Line::new(width, look);
    let (name, mark, style) = match state.activity() {
        Activity::Starting => ("starting", look.symbol("◌", "."), Style::DIM),
        Activity::NoSession => ("no session", "!", Style::color(Color::Red)),
        Activity::Idle => ("idle", look.symbol("●", "*"), Style::color(Color::Green)),
        Activity::Working => ("working", look.symbol("◐", "~"), Style::color(Color::Cyan)),
        Activity::NeedsApproval => ("needs approval", "?", Style::color(Color::Yellow)),
        Activity::Cancelling => (
            "cancelling",
            look.symbol("◐", "~"),
            Style::color(Color::Yellow),
        ),
        Activity::Disconnected => ("disconnected", "!", Style::color(Color::Red)),
    };
    line.text(
        &format!("{mark} {name}"),
        Style {
            bold: true,
            ..style
        },
    );
    if let Some(turn) = &state.turn {
        let time = now.saturating_duration_since(turn.started);
        line.text(&format!(" {}", duration(time, false)), style);
    }
    let separator = look.symbol(" │ ", " | ");
    for (index, field) in fields(state, message, mouse).iter().enumerate() {
        let field = SafeText::one_line(field);
        let wide = |text| text::clusters(text).map(|c| c.width).sum::<usize>();
        // Whole fields only, and none after one that is missing. But the beginning
        // of a message is better than no message.
        let is_message = index == 0 && message.is_some();
        if wide(separator) + wide(field.as_str()) > line.left() && !is_message {
            break;
        }
        line.text(separator, Style::DIM);
        line.text(field.as_str(), Style::PLAIN);
    }
    line.finish()
}

/// The fields after the activity, the most important first.
fn fields(state: &State, message: Option<&str>, mouse: bool) -> Vec<String> {
    let mut fields: Vec<String> = message.map(str::to_string).into_iter().collect();
    if !mouse {
        fields.push("mouse off (F2)".into());
    }
    let mut count = |name: &str, count: usize| {
        if count > 0 {
            fields.push(format!("{name} {count}"));
        }
    };
    // Agents that work for this one are not reported by any agent we know.
    count("agents", usize::from(state.turn.is_some()));
    count("tasks", state.active_tools());
    count("queued", state.queue.len());
    if let Some((done, all)) = state.plan() {
        fields.push(format!("plan {done}/{all}"));
    }
    if let (Some(used), Some(size @ 1..)) = (state.usage.used, state.usage.size) {
        let percent = u128::from(used) * 100 / u128::from(size);
        fields.push(format!("ctx {percent}%"));
    }
    if let Some(cost) = &state.usage.cost {
        fields.push(format!("{:.2} {}", cost.amount, cost.currency));
    }
    for category in ["mode", "model"] {
        fields.extend(state.option(category).map(str::to_string));
    }
    fields.push(directory(&state.cwd, std::env::home_dir().as_deref()));
    fields
}

fn directory(cwd: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| cwd.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => cwd.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    const LOOK: Look = Look {
        color: false,
        unicode: true,
    };

    #[test]
    fn fields_are_dropped_from_the_end() {
        let mut state = State::new("/work/x".into());
        let now = Instant::now();
        let show = |state: &State, width| {
            let line = draw(state, now, None, true, width, LOOK);
            // Without the styles.
            let mut parts = line.split('\x1b');
            let first = parts.next().unwrap_or_default().to_string();
            let rest = parts.map(|part| part.split_once(['m', 'K']).unwrap().1);
            first + &rest.collect::<String>()
        };
        assert_eq!(show(&state, 40), "◌ starting │ /work/x");
        let session = SessionId("s".into());
        for event in [
            AgentEvent::Ready {
                agent: AgentInfo::default(),
                features: Features::default(),
            },
            AgentEvent::SessionStarted {
                session: session.clone(),
            },
            AgentEvent::Usage {
                session,
                usage: Usage {
                    used: Some(50),
                    size: Some(200),
                    cost: Some(Cost {
                        amount: 1.5,
                        currency: "USD\x1b[2J".into(),
                    }),
                },
            },
        ] {
            state.apply(event, now);
            state.next_session();
        }
        state.queue.extend(["a".into(), "b".into()]);
        assert!(state.next_prompt(now).is_some());
        let full = "◐ working 0s │ agents 1 │ queued 1 │ ctx 25% │ 1.50 USD\u{fffd}[2J │ /work/x";
        assert_eq!(show(&state, 100), full);
        assert_eq!(show(&state, 40), "◐ working 0s │ agents 1 │ queued 1");
        assert_eq!(show(&state, 20), "◐ working 0s");
        assert_eq!(show(&state, 6), "◐ work");
        let long = draw(&state, now, Some("a long message"), true, 24, LOOK);
        assert!(long.contains("a long m"), "{long}");
        assert!(!long.contains("agents"), "{long}");
        // The agent has not said yet that it stopped.
        assert!(state.cancel(now).is_some());
        assert!(show(&state, 100).contains("cancelling 0s"));
    }

    #[test]
    fn directories() {
        let show = |cwd: &str| directory(Path::new(cwd), Some(Path::new("/home/a")));
        assert_eq!(show("/home/a"), "~");
        assert_eq!(show("/home/a/x"), "~/x");
        assert_eq!(show("/home/ab"), "/home/ab");
    }
}
