//! The last row of the screen.

use std::ops::Range;
use std::path::Path;
use std::time::Instant;

use super::line::{Color, Line, Look, Style};
use super::numbers::{duration, percent, short};
use super::sanitize::SafeText;
use super::text;
use crate::model::state::{Activity, State, Tool, ToolState};

/// A field that shows more, or changes something, when it is clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// Numbers for the context, or only how full it is.
    Context,
    /// What came since the place that the user has marked.
    Mark,
    /// An option of the agent with this category.
    Setting(&'static str),
    /// The agents that work for this one.
    Agents,
    Tasks,
    Plan,
    Directory,
}

/// Categories of options with a field, and their names.
const SETTINGS: [(&str, &str); 4] = [
    ("mode", "Mode"),
    ("sandbox", "Sandbox"),
    ("model", "Model"),
    ("thought_level", "Effort"),
];

/// The fields that can be clicked, and their columns.
pub type Places = Vec<(Range<usize>, Field)>;

/// Draw the status line. The message is shown for a short time only.
pub fn draw(
    state: &State,
    now: Instant,
    message: Option<&str>,
    viewing: Option<&str>,
    numbers: bool,
    width: usize,
    look: Look,
) -> (String, Places) {
    let mut places = Vec::new();
    let mut line = Line::new(width, look);
    let turning = || {
        let start = state.turn.as_ref().map_or(now, |turn| turn.started);
        look.turning(now.saturating_duration_since(start))
    };
    let (name, mark, style) = match state.activity() {
        Activity::Starting => ("starting", look.symbol("◌", "."), Style::DIM),
        Activity::NoSession => ("no session", "!", Style::color(Color::Red)),
        Activity::Idle => ("idle", look.symbol("●", "*"), Style::color(Color::Green)),
        Activity::Working => ("working", turning(), Style::color(Color::Cyan)),
        Activity::NeedsApproval => {
            let first = state.asks.front();
            let is_question = first.is_some_and(|ask| ask.ask.question.is_some());
            let name = if is_question {
                "has a question"
            } else {
                "needs approval"
            };
            (name, "?", Style::color(Color::Yellow))
        }
        Activity::Cancelling => ("cancelling", turning(), Style::color(Color::Yellow)),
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
    if let Some(what) = viewing {
        // The rest of the line is about the session, whatever the user watches.
        line.text(separator, Style::DIM);
        line.text(&format!("viewing a {what}"), Style::color(Color::Cyan));
    }
    for (index, (text, field)) in fields(state, message, numbers).iter().enumerate() {
        let text = SafeText::one_line(text);
        let wide = |text| text::clusters(text).map(|c| c.width).sum::<usize>();
        // Whole fields only, and none after one that is missing. But the beginning
        // of a message is better than no message.
        let is_message = index == 0 && message.is_some();
        if wide(separator) + wide(text.as_str()) > line.left() && !is_message {
            break;
        }
        line.text(separator, Style::DIM);
        let start = width - line.left();
        // What does nothing steps back.
        let is_plain = field.is_some() || is_message;
        let style = if is_plain { Style::PLAIN } else { Style::DIM };
        line.text(text.as_str(), style);
        places.extend(field.map(|field| (start..width - line.left(), field)));
    }
    (line.finish(), places)
}

/// The fields after the activity, the most important first.
fn fields(state: &State, message: Option<&str>, numbers: bool) -> Vec<(String, Option<Field>)> {
    let mut fields: Vec<_> = message.map(|m| (m.to_string(), None)).into_iter().collect();
    let mut count = |name: &str, count: usize, field| {
        if count > 0 {
            fields.push((format!("{name} {count}"), field));
        }
    };
    let field = state.all_helpers().next().map(|_| Field::Agents);
    let agents = usize::from(state.turn.is_some()) + state.helpers().count();
    count("agents", agents, field);
    count("tasks", state.active_tools().count(), Some(Field::Tasks));
    count("queued", state.queue.len(), None);
    if let Some((done, all)) = state.plan() {
        fields.push((format!("plan {done}/{all}"), Some(Field::Plan)));
    }
    if let (Some(used), Some(size @ 1..)) = (state.usage.used, state.usage.size) {
        let mut text = format!("ctx {}%", percent(used, size));
        if numbers {
            text.push_str(&format!(" {} of {}", short(used), short(size)));
        }
        fields.push((text, Some(Field::Context)));
    }
    if let Some(text) = since_mark(state) {
        fields.push((format!("mark {text}"), Some(Field::Mark)));
    }
    if let Some(cost) = &state.usage.cost {
        fields.push((format!("{:.2} {}", cost.amount, cost.currency), None));
    }
    for (category, _) in SETTINGS {
        let is_effort = category == "thought_level";
        let name = match category {
            "thought_level" => "effort ",
            "sandbox" => "sandbox ",
            _ => "",
        };
        // One that cannot be another says nothing.
        let is_open = !is_effort
            || state
                .options
                .iter()
                .any(|o| o.category.as_deref() == Some(category) && o.choices.len() > 1);
        let value = state.option(category).filter(|_| is_open);
        let field = Some(Field::Setting(category));
        fields.extend(value.map(|value| (format!("{name}{value}"), field)));
    }
    let cwd = directory(&state.cwd, std::env::home_dir().as_deref());
    fields.push((cwd, Some(Field::Directory)));
    fields
}

/// All that can be used in the status line, with a name and the whole value.
pub fn list(state: &State) -> Vec<(Field, &'static str, String)> {
    let mut list = Vec::new();
    let usage = &state.usage;
    if let Some(used) = usage.used {
        let mut text = short(used);
        if let Some(size @ 1..) = usage.size {
            text.push_str(&format!(" of {} ({}%)", short(size), percent(used, size)));
        }
        if let Some(cost) = &usage.cost {
            text.push_str(&format!(", {:.2} {}", cost.amount, cost.currency));
        }
        list.push((Field::Context, "Context", text));
    }
    if let Some(text) = since_mark(state) {
        let text = format!("{text} since then, /forget takes it out");
        list.push((Field::Mark, "Mark", text));
    }
    for (category, name) in SETTINGS {
        let value = state.option(category);
        list.extend(value.map(|value| (Field::Setting(category), name, value.into())));
    }
    let all = state.all_helpers().count();
    if all > 0 {
        let working = state.helpers().count();
        let text = format!("main, and {all} that it has started, {working} at work");
        list.push((Field::Agents, "Agents", text));
    }
    let tasks = state.active_tools().count();
    if tasks > 0 {
        let running = |(_, tool): &(usize, &Tool)| tool.state == ToolState::Running;
        let running = state.active_tools().filter(running).count();
        let text = format!("{running} running, {} waiting", tasks - running);
        list.push((Field::Tasks, "Tasks", text));
    }
    if let Some((done, all)) = state.plan() {
        let text = format!("{done} of {all} steps done");
        list.push((Field::Plan, "Plan", text));
    }
    let cwd = state.cwd.display().to_string();
    list.push((Field::Directory, "Directory", cwd));
    list
}

/// The tokens that `/forget` would take out.
fn since_mark(state: &State) -> Option<String> {
    let (mark, used) = (state.usage.mark?, state.usage.used?);
    // Less if a summary has made room.
    Some(format!("+{}", short(used.saturating_sub(mark))))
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
            let (line, _) = draw(state, now, None, None, false, width, LOOK);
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
                    mark: None,
                },
            },
        ] {
            state.apply(event, now);
            state.next_session();
        }
        state.queue.extend(["a", "b"].map(|t| t.to_string().into()));
        assert!(state.next_prompt(now).is_some());
        let full = "◐ working 0s │ agents 1 │ queued 1 │ ctx 25% │ 1.50 USD\u{fffd}[2J │ /work/x";
        assert_eq!(show(&state, 100), full);
        assert_eq!(show(&state, 40), "◐ working 0s │ agents 1 │ queued 1");
        assert_eq!(show(&state, 20), "◐ working 0s");
        assert_eq!(show(&state, 6), "◐ work");
        let (long, _) = draw(&state, now, Some("a long message"), None, false, 24, LOOK);
        assert!(long.contains("a long m"), "{long}");
        assert!(!long.contains("agents"), "{long}");
        // Columns belong to what is there, with the numbers too.
        let (_, places) = draw(&state, now, None, None, true, 60, LOOK);
        assert_eq!(places, [(37..54, Field::Context)]);
        // The agent has not said yet that it stopped.
        assert!(state.cancel(now).is_some());
        assert!(show(&state, 100).contains("cancelling 0s"));
    }

    #[test]
    fn a_mark() {
        let mut state = State::new("/x".into());
        let fields = |state: &State| {
            let all = fields(state, None, false).into_iter();
            let mut marks = all.filter(|(_, field)| *field == Some(Field::Mark));
            marks.next().map(|(text, _)| text)
        };
        state.usage.used = Some(20_000);
        assert_eq!(fields(&state), None);
        state.usage.mark = Some(2_000);
        assert_eq!(fields(&state).unwrap(), "mark +18k");
        let listed = list(&state).into_iter().find(|one| one.0 == Field::Mark);
        assert!(listed.unwrap().2.starts_with("+18k since then"));
        state.usage.used = Some(1_000);
        assert_eq!(fields(&state).unwrap(), "mark +0");
    }

    #[test]
    fn directories() {
        let show = |cwd: &str| directory(Path::new(cwd), Some(Path::new("/home/a")));
        assert_eq!(show("/home/a"), "~");
        assert_eq!(show("/home/a/x"), "~/x");
        assert_eq!(show("/home/ab"), "/home/ab");
    }
}
