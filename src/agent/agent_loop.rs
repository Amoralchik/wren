//! The loop itself: call the model, run its tool calls, repeat until it
//! answers or a budget runs out. It hands out its progress after every step,
//! and can go on from any of them.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::model::{Message, Model, ModelError, Reply, Request, ToolCall, ToolSpec};

/// How long one model call may take, whatever the budget has left.
const SHORTEST_CALL: Duration = Duration::from_secs(30);
const LONGEST_CALL: Duration = Duration::from_secs(300);
/// Extra time to sum up once the budget is gone.
const WRAP_UP_TIME: Duration = Duration::from_secs(120);
/// How often a reply without an answer is asked for again. Unlike a call that
/// failed, each of them costs money.
const EMPTY_RETRIES: u32 = 2;

/// When a conversation outgrows this, its oldest tool results are dropped
/// until it is down to `SHRUNK_CHARS`.
const MAX_CHARS: usize = 240_000;
const SHRUNK_CHARS: usize = 160_000;
const DROPPED: &str = "[dropped to save space; run it again if you still need it]";

const WRAP_UP: &str = "Your budget for this job is used up, so you cannot call tools any more. \
    Answer now with what you found so far, and say plainly what you did not get to check. \
    When a missing permission is what stopped you, name the one that would help most, with its \
    /allow line if a tool gave you one.";

/// From how many steps before the end the model is told.
const LAST_STEPS: u32 = 3;

/// Hard limits for one job. The first one hit ends the search, and the model
/// gets one last call to sum up.
pub struct Budget {
    pub turns: u32,
    pub time: Duration,
    /// Only enforced when the provider reports what each call cost.
    pub cost_usd: f64,
    /// Pauses before asking a busy or unreachable model again.
    pub retry_waits: &'static [Duration],
}

/// Everything needed to go on with a job later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub messages: Vec<Message>,
    pub turns: u32,
    pub cost_usd: f64,
    /// Time spent working, not counting any time the daemon was down.
    pub seconds: f64,
    /// Why the answer at the end is not complete, if so.
    #[serde(default)]
    pub cut_off: Option<String>,
}

impl Progress {
    /// A job that has not started. `earlier` holds the questions and answers
    /// that came before it in the same chat.
    pub fn new(system_prompt: &str, earlier: &[(String, String)], question: &str) -> Self {
        let mut messages = vec![Message::system(system_prompt)];
        for (asked, answered) in earlier {
            messages.push(Message::user(asked));
            messages.push(Message::assistant(answered));
        }
        messages.push(Message::user(question));
        Self {
            messages,
            turns: 0,
            cost_usd: 0.0,
            seconds: 0.0,
            cut_off: None,
        }
    }

    /// The tool calls of the last reply that have no result yet.
    fn pending_calls(&self) -> Vec<ToolCall> {
        let Some(last_reply) = self.messages.iter().rposition(|m| m.role == "assistant") else {
            return Vec::new();
        };
        let results = self.messages[last_reply + 1..]
            .iter()
            .filter(|m| m.role == "tool")
            .count();
        let calls = self.messages[last_reply].tool_calls.iter().flatten();
        calls.skip(results).cloned().collect()
    }

    /// The model's answer, once its last reply asks for no more tools.
    fn answer(&self) -> Option<String> {
        let last = self.messages.last()?;
        let done = last.role == "assistant" && !last.calls_tools();
        done.then(|| last.content.clone().unwrap_or_default())
    }

    /// Every tool call with what it returned.
    fn looks(&self) -> Vec<Look> {
        let calls = self.messages.iter().flat_map(|m| m.tool_calls.iter());
        let results = self.messages.iter().filter(|m| m.role == "tool");
        calls
            .flatten()
            .zip(results)
            .map(|(call, result)| {
                Look::new(
                    &call.function.name,
                    &call.function.arguments,
                    result.content.as_deref().unwrap_or_default(),
                )
            })
            .collect()
    }

    fn outcome(self, answer: String, stopped: Option<String>) -> Outcome {
        Outcome {
            looks: self.looks(),
            answer,
            turns: self.turns,
            cost_usd: self.cost_usd,
            stopped,
            waits: false,
        }
    }
}

/// One tool call, and a fingerprint of its result: enough to see later
/// whether it still returns the same, without keeping the text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Look {
    pub tool: String,
    pub arguments: String,
    result: u64,
}

impl Look {
    fn new(tool: &str, arguments: &str, result: &str) -> Self {
        Self {
            tool: tool.to_owned(),
            arguments: arguments.to_owned(),
            result: fingerprint(result),
        }
    }

    pub fn returned(&self, result: &str) -> bool {
        self.result == fingerprint(result)
    }
}

/// Another Rust version may count differently. That costs one model call.
fn fingerprint(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug)]
pub struct Outcome {
    pub answer: String,
    pub turns: u32,
    pub cost_usd: f64,
    /// Set when a budget stopped the loop before the model finished.
    pub stopped: Option<String>,
    /// What the answer is based on.
    pub looks: Vec<Look>,
    /// There is no answer yet: the owner has to say something first.
    pub waits: bool,
}

/// The owner's money, across all jobs.
pub struct Purse<'a> {
    /// Why no more may be spent, if so. Asked before every model call.
    pub closed: &'a dyn Fn() -> Option<String>,
    /// Told what every answered call cost, when the provider says.
    pub spent: &'a dyn Fn(Option<f64>),
}

/// What the loop works with.
pub struct Setup<'a> {
    pub model: &'a dyn Model,
    pub tools: &'a [ToolSpec],
    /// Returns nothing when the owner has to answer first. The same call then
    /// runs again when the job goes on.
    pub run_tool: &'a dyn Fn(&str, &str) -> Option<String>,
    /// Called after every step.
    pub save: &'a dyn Fn(&Progress),
    pub budget: &'a Budget,
    pub purse: &'a Purse<'a>,
}

pub fn run(setup: &Setup, mut progress: Progress) -> Result<Outcome, String> {
    let started = Instant::now();
    let seconds_before = progress.seconds;
    // Not even a call to sum up. The progress stays, so the job can be tried
    // again later.
    if progress.answer().is_none()
        && let Some(reason) = (setup.purse.closed)()
    {
        return Err(reason);
    }
    loop {
        for call in progress.pending_calls() {
            let Some(result) = (setup.run_tool)(&call.function.name, &call.function.arguments)
            else {
                let mut outcome = progress.outcome(String::new(), None);
                outcome.waits = true;
                return Ok(outcome);
            };
            progress
                .messages
                .push(Message::tool_result(&call.id, &result));
            progress.seconds = seconds_before + started.elapsed().as_secs_f64();
            (setup.save)(&progress);
        }
        if let Some(answer) = progress.answer() {
            let cut_off = progress.cut_off.take();
            return Ok(progress.outcome(answer, cut_off));
        }
        if let Some(reason) =
            over_budget(setup.budget, &progress).or_else(|| (setup.purse.closed)())
        {
            return wrap_up(setup, progress, reason);
        }

        shrink(&mut progress.messages, MAX_CHARS, SHRUNK_CHARS);
        let time_left = setup.budget.time.as_secs_f64() - progress.seconds;
        let mut messages = progress.messages.clone();
        messages.extend(few_steps_left(setup.budget, &progress));
        let reply = ask(
            setup,
            &messages,
            true,
            Duration::from_secs_f64(time_left.max(0.0)),
        )?;
        progress.turns += 1;
        progress.cost_usd += reply.cost_usd.unwrap_or(0.0);
        progress.cut_off = reply.cut_off();
        progress.messages.push(reply.message);
        progress.seconds = seconds_before + started.elapsed().as_secs_f64();
        (setup.save)(&progress);
    }
}

/// Calls the model, and again after a pause while the trouble may pass and
/// there is time left. A reply without an answer is trouble too. What such
/// replies cost is part of the cost of the one that is returned.
fn ask(
    setup: &Setup,
    messages: &[Message],
    may_call_tools: bool,
    time_left: Duration,
) -> Result<Reply, String> {
    let started = Instant::now();
    let mut waits = setup.budget.retry_waits.iter();
    let mut empty = 0;
    let mut wasted = 0.0;
    loop {
        let left = time_left.saturating_sub(started.elapsed());
        let ModelError { text, passing } = match setup.model.complete(&Request {
            messages,
            tools: setup.tools,
            may_call_tools,
            timeout: left.clamp(SHORTEST_CALL, LONGEST_CALL),
        }) {
            Ok(mut reply) => {
                (setup.purse.spent)(reply.cost_usd);
                let Some(problem) = reply.problem(may_call_tools) else {
                    reply.cost_usd = reply.cost_usd.map(|cost| cost + wasted);
                    return Ok(reply);
                };
                empty += 1;
                wasted += reply.cost_usd.unwrap_or(0.0);
                if empty > EMPTY_RETRIES || (setup.purse.closed)().is_some() {
                    return Err(problem.text);
                }
                problem
            }
            Err(error) => error,
        };
        let left = time_left.saturating_sub(started.elapsed());
        match waits.next() {
            Some(wait) if passing && *wait < left => thread::sleep(*wait),
            _ => return Err(text),
        }
    }
}

/// One last call without tools, so the work so far is not wasted. When it
/// fails the job fails, and trying it again comes straight back here.
fn wrap_up(setup: &Setup, mut progress: Progress, reason: String) -> Result<Outcome, String> {
    let mut messages = progress.messages.clone();
    messages.push(Message::user(WRAP_UP));
    shrink(&mut messages, MAX_CHARS, SHRUNK_CHARS);
    let reply = ask(setup, &messages, false, WRAP_UP_TIME)
        .map_err(|error| format!("{reason}, and summing up failed: {error}"))?;
    progress.cost_usd += reply.cost_usd.unwrap_or(0.0);
    let reason = match reply.cut_off() {
        Some(cut_off) => format!("{reason}, and {cut_off}"),
        None => reason,
    };
    let answer = reply.message.content.unwrap_or_default();
    Ok(progress.outcome(answer, Some(reason)))
}

/// Tells the model that the end is near, so it does not start on something
/// new. Only sent along, never saved: the next step has another number.
fn few_steps_left(budget: &Budget, progress: &Progress) -> Option<Message> {
    let left = budget.turns.saturating_sub(progress.turns);
    (progress.turns > 0 && left <= LAST_STEPS).then(|| {
        Message::user(&format!(
            "Not from the owner: steps left for this job, your answer included: {left}. Do only \
             what the answer still needs most, or answer now."
        ))
    })
}

fn over_budget(budget: &Budget, progress: &Progress) -> Option<String> {
    if progress.turns >= budget.turns {
        Some(format!("the limit of {} steps is reached", budget.turns))
    } else if progress.seconds >= budget.time.as_secs_f64() {
        Some(format!(
            "the limit of {} seconds is reached",
            budget.time.as_secs()
        ))
    } else if progress.cost_usd >= budget.cost_usd {
        Some(format!("the limit of ${} is reached", budget.cost_usd))
    } else {
        None
    }
}

/// Drops the oldest tool results once the conversation is longer than `max`,
/// until it fits in `target`. What the model said and noted always stays.
fn shrink(messages: &mut [Message], max: usize, target: usize) {
    let mut size: usize = messages.iter().map(size_of_message).sum();
    if size <= max {
        return;
    }
    for message in messages.iter_mut().filter(|m| m.role == "tool") {
        if size <= target {
            return;
        }
        let before = size_of_message(message);
        if before > DROPPED.len() {
            message.content = Some(DROPPED.to_owned());
            size = size - before + DROPPED.len();
        }
    }
}

fn size_of_message(message: &Message) -> usize {
    let calls = message.tool_calls.iter().flatten();
    message.content.as_ref().map_or(0, String::len)
        + calls.map(|c| c.function.arguments.len()).sum::<usize>()
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    use super::{Budget, DROPPED, Outcome, Progress, Purse, Setup, WRAP_UP, run, shrink};
    use crate::agent::model::{FunctionCall, Message, Model, ModelError, Reply, Request, ToolCall};

    /// Replays scripted replies and records what it was sent.
    struct Scripted {
        replies: RefCell<Vec<Result<Reply, ModelError>>>,
        seen: RefCell<Vec<(Vec<Message>, bool)>>,
    }

    impl Scripted {
        fn new(replies: Vec<Reply>) -> Self {
            Self::with_errors(replies.into_iter().map(Ok).collect())
        }

        fn with_errors(mut replies: Vec<Result<Reply, ModelError>>) -> Self {
            replies.reverse();
            Self {
                replies: RefCell::new(replies),
                seen: RefCell::new(Vec::new()),
            }
        }
    }

    impl Model for Scripted {
        fn complete(&self, request: &Request) -> Result<Reply, ModelError> {
            self.seen
                .borrow_mut()
                .push((request.messages.to_vec(), request.may_call_tools));
            self.replies
                .borrow_mut()
                .pop()
                .unwrap_or_else(|| Err(error("the script ran out", false)))
        }
    }

    fn error(text: &str, passing: bool) -> ModelError {
        ModelError {
            text: text.to_owned(),
            passing,
        }
    }

    fn says(text: &str) -> Reply {
        Reply {
            message: Message::assistant(text),
            cost_usd: Some(0.01),
            finish_reason: None,
            refusal: None,
        }
    }

    fn calls(ids: &[&str]) -> Reply {
        let calls = ids.iter().map(|id| ToolCall {
            id: (*id).to_owned(),
            kind: "function".to_owned(),
            function: FunctionCall {
                name: "shell".to_owned(),
                arguments: format!("args {id}"),
            },
        });
        Reply {
            message: Message {
                content: None,
                tool_calls: Some(calls.collect()),
                ..Message::assistant("")
            },
            cost_usd: Some(0.01),
            finish_reason: None,
            refusal: None,
        }
    }

    fn budget() -> Budget {
        Budget {
            turns: 5,
            time: Duration::from_secs(60),
            cost_usd: 1.0,
            retry_waits: &[Duration::ZERO, Duration::ZERO],
        }
    }

    /// Runs with an echoing tool, and returns every saved step as well.
    fn go(
        model: &Scripted,
        budget: &Budget,
        progress: Progress,
    ) -> (Result<Outcome, String>, Vec<Progress>) {
        go_with_purse(model, budget, progress, f64::INFINITY)
    }

    /// The same, with this much money left.
    fn go_with_purse(
        model: &Scripted,
        budget: &Budget,
        progress: Progress,
        money: f64,
    ) -> (Result<Outcome, String>, Vec<Progress>) {
        let left = Cell::new(money);
        let saved = RefCell::new(Vec::new());
        let result = run(
            &Setup {
                model,
                tools: &[],
                run_tool: &|name, arguments| Some(format!("ran {name} with {arguments}")),
                save: &|progress| saved.borrow_mut().push(progress.clone()),
                budget,
                purse: &Purse {
                    closed: &|| (left.get() <= 0.0).then(|| "no money left".to_owned()),
                    spent: &|cost| left.set(left.get() - cost.unwrap_or(0.0)),
                },
            },
            progress,
        );
        (result, saved.into_inner())
    }

    fn start() -> Progress {
        Progress::new("sys", &[], "disk?")
    }

    #[test]
    fn answers_directly_when_no_tool_is_needed() {
        let model = Scripted::new(vec![says("hello")]);
        let outcome = go(&model, &budget(), start()).0.expect("runs");
        assert_eq!(outcome.answer, "hello");
        assert_eq!(outcome.turns, 1);
        assert!(outcome.stopped.is_none());
    }

    #[test]
    fn earlier_messages_of_the_chat_come_before_the_question() {
        let earlier = [("disk?".to_owned(), "40% full".to_owned())];
        assert_eq!(
            Progress::new("sys", &earlier, "in GB?").messages,
            [
                Message::system("sys"),
                Message::user("disk?"),
                Message::assistant("40% full"),
                Message::user("in GB?")
            ]
        );
    }

    #[test]
    fn feeds_tool_results_back_to_the_model() {
        let model = Scripted::new(vec![calls(&["c1"]), says("disk is 40% full")]);
        let outcome = go(&model, &budget(), start()).0.expect("runs");
        assert_eq!(outcome.answer, "disk is 40% full");
        assert_eq!(outcome.turns, 2);
        assert!((outcome.cost_usd - 0.02).abs() < 1e-9);
        assert_eq!(
            model.seen.borrow()[1].0.last(),
            Some(&Message::tool_result("c1", "ran shell with args c1"))
        );
    }

    #[test]
    fn goes_on_from_any_saved_step_without_repeating_work() {
        let script = || vec![calls(&["c1", "c2"]), calls(&["c3"]), says("done")];
        let (whole, steps) = go(&Scripted::new(script()), &budget(), start());
        whole.expect("runs");
        // Reply, two results, reply, result, answer.
        assert_eq!(steps.len(), 6);

        for step in steps {
            let turns_done = step.turns as usize;
            let rest = script().into_iter().skip(turns_done).collect();
            let model = Scripted::new(rest);
            let messages_done = step.messages.len();
            let (result, more) = go(&model, &budget(), step);
            let outcome = result.expect("resumes");
            assert_eq!((outcome.answer.as_str(), outcome.turns), ("done", 3));
            assert_eq!(model.seen.borrow().len(), 3 - turns_done);
            if let Some(end) = more.last() {
                assert_eq!(end.messages.len(), 8);
                assert_eq!(more.len(), 8 - messages_done);
            }
        }
    }

    #[test]
    fn a_used_up_budget_still_ends_in_an_answer() {
        let tight_turns = Budget {
            turns: 2,
            ..budget()
        };
        let tight_cost = Budget {
            cost_usd: 0.02,
            ..budget()
        };
        let tight_time = Budget {
            time: Duration::ZERO,
            ..budget()
        };
        for (tight, turns, reason) in [
            (tight_turns, 2, "the limit of 2 steps is reached"),
            (tight_cost, 2, "the limit of $0.02 is reached"),
            (tight_time, 0, "the limit of 0 seconds is reached"),
        ] {
            let mut replies = vec![calls(&["c1"]), calls(&["c2"])];
            replies.truncate(turns);
            replies.push(says("so far: 40%"));
            let model = Scripted::new(replies);
            let outcome = go(&model, &tight, start()).0.expect("runs");
            assert_eq!(outcome.answer, "so far: 40%");
            assert_eq!(outcome.stopped.as_deref(), Some(reason));
            assert_eq!(outcome.turns as usize, turns);

            let seen = model.seen.borrow();
            let (messages, may_call_tools) = seen.last().expect("a last call");
            assert_eq!(messages.last(), Some(&Message::user(WRAP_UP)));
            assert!(!may_call_tools);
        }
    }

    #[test]
    fn the_model_is_told_when_few_steps_are_left() {
        let model = Scripted::new(vec![
            calls(&["c1"]),
            calls(&["c2"]),
            calls(&["c3"]),
            says("done"),
        ]);
        let (result, saved) = go(&model, &budget(), start());
        result.expect("runs");
        let told = |messages: &[Message]| {
            let last = messages.last().and_then(|m| m.content.clone());
            last.filter(|text| text.contains("steps left"))
        };
        let seen = model.seen.borrow();
        let told_each: Vec<_> = seen.iter().map(|(messages, _)| told(messages)).collect();
        assert_eq!(told_each[..2], [None, None]);
        assert!(told_each[2].as_ref().is_some_and(|t| t.contains(": 3.")));
        assert!(told_each[3].as_ref().is_some_and(|t| t.contains(": 2.")));
        // It is not part of the conversation that is kept.
        for step in saved {
            let users = step.messages.iter().filter(|m| m.role == "user");
            assert_eq!(users.count(), 1);
        }
    }

    #[test]
    fn an_empty_purse_ends_the_job_and_starts_no_other() {
        let start = || Progress::new("system", &[], "question");
        // Emptied by the first call: one more to sum up, and that is it.
        let model = Scripted::new(vec![calls(&["a"]), says("so far")]);
        let (result, saved) = go_with_purse(&model, &budget(), start(), 0.005);
        let outcome = result.expect("an answer");
        assert_eq!(outcome.answer, "so far");
        assert_eq!(outcome.stopped.as_deref(), Some("no money left"));

        // Empty from the start: no call at all, for a new job or an old one.
        for progress in [start(), saved[1].clone()] {
            let model = Scripted::new(vec![says("never asked")]);
            let (result, _) = go_with_purse(&model, &budget(), progress, 0.0);
            assert_eq!(result.expect_err("refused"), "no money left");
            assert!(model.seen.borrow().is_empty());
        }
    }

    #[test]
    fn a_failed_summing_up_can_be_tried_again() {
        let tight = Budget {
            turns: 1,
            ..budget()
        };
        let model = Scripted::with_errors(vec![Ok(calls(&["c1"])), Err(error("gone", false))]);
        let (result, steps) = go(&model, &tight, start());
        assert!(result.expect_err("fails").contains("gone"));

        let last = steps.last().expect("a saved step").clone();
        let model = Scripted::new(vec![says("so far: 40%")]);
        let outcome = go(&model, &tight, last).0.expect("runs");
        assert_eq!(outcome.answer, "so far: 40%");
    }

    #[test]
    fn a_passing_model_error_is_tried_again_and_a_lasting_one_is_not() {
        let busy = || Err(error("busy", true));
        let model = Scripted::with_errors(vec![busy(), busy(), Ok(says("hi"))]);
        assert_eq!(go(&model, &budget(), start()).0.expect("runs").answer, "hi");

        let model = Scripted::with_errors(vec![busy(), busy(), busy(), Ok(says("late"))]);
        assert_eq!(go(&model, &budget(), start()).0.expect_err("fails"), "busy");

        let model = Scripted::with_errors(vec![Err(error("bad key", false)), Ok(says("no"))]);
        assert_eq!(
            go(&model, &budget(), start()).0.expect_err("fails"),
            "bad key"
        );
    }

    #[test]
    fn an_empty_answer_is_asked_for_again_and_never_counts_as_done() {
        let model = Scripted::new(vec![says(""), says(" \n"), says("40%")]);
        let outcome = go(&model, &budget(), start()).0.expect("runs");
        assert_eq!(outcome.answer, "40%");
        assert!((outcome.cost_usd - 0.03).abs() < 1e-9, "all of them cost");

        let patient = Budget {
            retry_waits: &[Duration::ZERO; 6],
            ..budget()
        };
        let model = Scripted::new((0..7).map(|_| says("")).collect());
        let error = go(&model, &patient, start()).0.expect_err("fails");
        assert!(error.contains("empty answer"), "{error}");
        assert_eq!(model.seen.borrow().len(), 3);

        // Not again once the money is gone.
        let model = Scripted::new(vec![says(""), says("40%")]);
        let (result, _) = go_with_purse(&model, &budget(), start(), 0.005);
        assert!(result.is_err());
        assert_eq!(model.seen.borrow().len(), 1);
    }

    #[test]
    fn an_answer_that_was_cut_off_says_so_also_after_a_restart() {
        let half = Reply {
            finish_reason: Some("length".to_owned()),
            ..says("The disk is")
        };
        let (result, steps) = go(&Scripted::new(vec![half]), &budget(), start());
        let last = steps.last().expect("a saved step").clone();
        let again = go(&Scripted::new(Vec::new()), &budget(), last).0;
        for outcome in [result.expect("runs"), again.expect("runs")] {
            assert_eq!(outcome.answer, "The disk is");
            assert!(outcome.stopped.expect("a reason").contains("cut off"));
        }
    }

    #[test]
    fn a_long_conversation_loses_its_oldest_tool_results_only() {
        let big = "x".repeat(1000);
        let mut messages = vec![
            Message::user(&big),
            Message::tool_result("c1", &big),
            Message::assistant(&big),
            Message::tool_result("c2", &big),
            Message::tool_result("c3", &big),
        ];
        let before = messages.clone();
        shrink(&mut messages, 5000, 3500);
        assert_eq!(messages, before);

        shrink(&mut messages, 4999, 3500);
        assert_eq!(messages[1], Message::tool_result("c1", DROPPED));
        assert_eq!(messages[3], Message::tool_result("c2", DROPPED));
        assert_eq!(
            (&messages[0], &messages[2], &messages[4]),
            (&before[0], &before[2], &before[4])
        );
    }
}
