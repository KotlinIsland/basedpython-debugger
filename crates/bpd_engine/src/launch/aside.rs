//! a request whose answer is not waited for by whoever holds the engine
//!
//! answering an evaluation runs the program's code, which takes as long as it
//! takes, and the engine is one object several front ends take turns with. one
//! that held it for the whole of an expression would have every other front end
//! wait for that expression — the person's Stop among them
//!
//! so a request about one stop can be made **aside**: it goes out tagged with
//! the stop, the answer comes back tagged with it, and between the two the
//! connection carries everything else. [`Debuggee::ask_aside`] is one look for
//! the answer, and between two of them the engine is anybody's
//!
//! ## a request that asks the agent several things
//!
//! a state query walks the stack, evaluates, and reads scopes, each as a
//! request of its own. it is written as one function that asks and waits, and it
//! stays that: when an answer has to be waited for, the function is left with
//! [`Error::Outstanding`], and once it has come the function is run again from
//! the start with every answer it was already given. nothing is sent twice, and
//! nobody else reaches the stop in between — the thread is answering, and the
//! next thing it is asked goes out in the turn that read the last answer

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bpd_core::{Addressed, Refusal, Reporting, Request, Response, SessionId};
use bpd_protocol::message::{FromAgent, FromEngine};

use super::{Attached, Debuggee, unexpected};
use crate::{Error, Result};

/// a request made aside, part way through
#[derive(Debug)]
pub struct Asking {
    session: SessionId,
    request: Request,
    /// what the agent has answered of it so far, in the order it was asked
    answers: Vec<FromAgent>,
    /// the part that has been sent and not answered
    waiting: Option<Ticket>,
}

impl Asking {
    /// `request`, to be made aside of `session`, if it is one that can be
    ///
    /// those that can run the program's code on the thread a stop holds and
    /// leave it held there. the rest are answered in the time it takes to read
    /// something, or let the thread go
    #[must_use]
    pub fn of(session: SessionId, request: &Request) -> Option<Self> {
        matches!(
            request,
            Request::Variables { .. }
                | Request::TemplateContext { .. }
                | Request::Evaluate { .. }
                | Request::SetVariable { .. }
                | Request::Facts { .. }
                | Request::Retainers { .. }
                | Request::DataBreakpointInfo { .. }
                | Request::Query { .. }
        )
        .then(|| Self {
            session,
            request: request.clone(),
            answers: Vec::new(),
            waiting: None,
        })
    }

    /// how many of the things it asks the agent have been answered
    ///
    /// one that grows between two looks is a request getting on, and one that
    /// does not is a thread still running the program's code
    #[must_use]
    pub const fn answered(&self) -> usize {
        self.answers.len()
    }
}

/// which of the requests a session made aside one is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ticket(u64);

/// the requests one session has out, or has had answered and not collected
#[derive(Debug)]
pub(super) struct Asides {
    issued: u64,
    out: Vec<Out>,
    /// the answers a request that is being run again already has
    again: Option<VecDeque<FromAgent>>,
    /// what was sent of the request being run
    sent: Option<Ticket>,
    /// the stops where something nobody was waiting for has finished
    finished: Vec<u64>,
}

#[derive(Debug)]
struct Out {
    ticket: Ticket,
    stop: u64,
    wanted: &'static str,
    state: State,
}

#[derive(Debug)]
enum State {
    /// nothing has come back
    Waiting,
    /// this has, and whoever asked has not collected it
    Answered(Box<FromAgent>),
    /// nothing has come back, and nobody is waiting for it
    LetBe,
}

impl Asides {
    pub(super) const fn none() -> Self {
        Self {
            issued: 0,
            out: Vec::new(),
            again: None,
            sent: None,
            finished: Vec::new(),
        }
    }

    /// whether the thread `stop` holds is still at something it was asked
    fn answering(&self, stop: u64) -> bool {
        self.out
            .iter()
            .any(|out| out.stop == stop && !matches!(out.state, State::Answered(_)))
    }

    /// an answer has arrived for what is out at `stop`
    ///
    /// one to something nobody asked is an error of the session it arrived on.
    /// what the agent says is input, so it is not an invariant of this process,
    /// and the other sessions of the debuggee are nothing to do with it
    pub(super) fn arrived(&mut self, stop: u64, answer: FromAgent) -> Result<()> {
        let Some(at) = self
            .out
            .iter()
            .position(|out| out.stop == stop && !matches!(out.state, State::Answered(_)))
        else {
            return Err(Error::UnexpectedEvent {
                event: format!("an answer about stop {stop}: {answer:?}"),
                expected: "answers to what was asked of a held thread, and nothing was \
                           being asked of that one",
            });
        };
        if matches!(self.out[at].state, State::LetBe) {
            self.out.remove(at);
            self.finished.push(stop);
        } else {
            self.out[at].state = State::Answered(Box::new(answer));
        }
        Ok(())
    }

    /// what `ticket` was answered with, once it has been
    fn collect(&mut self, ticket: Ticket) -> Option<FromAgent> {
        let at = self
            .out
            .iter()
            .position(|out| out.ticket == ticket && matches!(out.state, State::Answered(_)))?;
        match self.out.remove(at).state {
            State::Answered(answer) => Some(*answer),
            other => unreachable!("only an answered one is found, and this was {other:?}"),
        }
    }

    /// nobody is waiting for `ticket` any more
    fn let_be(&mut self, ticket: Ticket) {
        let Some(at) = self.out.iter().position(|out| out.ticket == ticket) else {
            return;
        };
        if matches!(self.out[at].state, State::Answered(_)) {
            let stop = self.out.remove(at).stop;
            self.finished.push(stop);
        } else {
            self.out[at].state = State::LetBe;
        }
    }
}

impl Attached {
    /// answer part of a request that is being made aside, if one is
    ///
    /// with what it was already answered, for as long as there is any of that,
    /// and by sending it otherwise
    pub(super) fn aside_of(
        &mut self,
        request: &FromEngine,
        expected: &'static str,
    ) -> Option<Result<FromAgent>> {
        let answers = self.asides.again.as_mut()?;
        if let Some(answer) = answers.pop_front() {
            return Some(match answer {
                FromAgent::Refused { reason } => Err(bpd_core::Error::Refused { reason }.into()),
                answer => Ok(answer),
            });
        }
        let stop = request
            .stop()
            .unwrap_or_else(|| unreachable!("what is made aside is about a stop, not {request:?}"));
        Some(match self.send_aside(stop, request.clone()) {
            Ok(ticket) => {
                self.asides.sent = Some(ticket);
                Err(Error::Outstanding { expected })
            }
            Err(error) => Err(error),
        })
    }

    /// send something about `stop` without waiting for the answer
    ///
    /// refused here when the thread is already answering something, rather than
    /// by the agent: an answer names the stop and no more, so a refusal of this
    /// one could not be told from the answer to the other
    pub(super) fn send_aside(&mut self, stop: u64, request: FromEngine) -> Result<Ticket> {
        if let Some(busy) = self
            .asides
            .out
            .iter()
            .find(|out| out.stop == stop && !matches!(out.state, State::Answered(_)))
        {
            return Err(bpd_core::Error::Refused {
                reason: Refusal::Busy {
                    stop,
                    answering: busy.wanted.to_string(),
                },
            }
            .into());
        }
        let wanted = request.wanted();
        self.session.send(&FromEngine::Aside {
            asked: Box::new(request),
        })?;
        self.asides.issued += 1;
        let ticket = Ticket(self.asides.issued);
        self.asides.out.push(Out {
            ticket,
            stop,
            wanted,
            state: State::Waiting,
        });
        Ok(ticket)
    }

    /// stop waiting for something sent aside
    pub(super) fn let_go_of(&mut self, ticket: Ticket) {
        self.asides.let_be(ticket);
    }

    /// look for the answer to something sent aside, for as long as `patience`
    /// and for ever without one
    pub(super) fn collect(
        &mut self,
        ticket: Ticket,
        patience: Option<Duration>,
        reporting: &mut dyn Reporting,
    ) -> Result<Option<FromAgent>> {
        const EXPECTED: &str = "the answer to something asked of a held thread";

        let until = patience.map(|patience| Instant::now() + patience);
        loop {
            if let Some(answer) = self.asides.collect(ticket) {
                return Ok(Some(answer));
            }
            if let Some(until) = until
                && !self.session.readable_by(until)?
            {
                return Ok(None);
            }
            match self.session.next_event()? {
                Some(event) => {
                    if let Some(other) = self.keep_for_later(event, reporting)? {
                        return Err(unexpected(&other, EXPECTED));
                    }
                }
                None => return Err(Error::AgentGone { expected: EXPECTED }),
            }
        }
    }
}

impl Debuggee {
    /// go on with a request made aside, giving up after `patience`
    ///
    /// `None` is the answer not being there yet. the caller lets go of the
    /// engine and comes back, or calls [`Self::let_be`]
    ///
    /// # errors
    ///
    /// as [`Self::dispatch`] for the request it is
    pub fn ask_aside(
        &mut self,
        asking: &mut Asking,
        patience: Duration,
        reporting: &mut dyn Reporting,
    ) -> Result<Option<Response>> {
        let until = Instant::now() + patience;
        loop {
            let id = bpd_core::only_session(
                &self.sessions(),
                Some(asking.session),
                asking.request.name(),
            )?;
            let at = self.index_of(id);
            if let Some(ticket) = asking.waiting {
                let left = until.saturating_duration_since(Instant::now());
                let Some(answer) = self.attached[at].collect(ticket, Some(left), reporting)? else {
                    return Ok(None);
                };
                asking.waiting = None;
                asking.answers.push(answer);
            }

            self.attached[at].asides.again = Some(asking.answers.iter().cloned().collect());
            self.attached[at].asides.sent = None;
            let answered = self.dispatch(Addressed::to(id, asking.request.clone()), reporting);
            self.attached[at].asides.again = None;
            match answered {
                Err(Error::Outstanding { .. }) => {
                    asking.waiting = self.attached[at].asides.sent.take();
                    assert!(
                        asking.waiting.is_some(),
                        "a request is left outstanding only by a part of it being sent"
                    );
                }
                answered => return answered.map(Some),
            }
        }
    }

    /// stop waiting for a request made aside
    ///
    /// what the agent is already answering it goes on answering: python cannot
    /// be interrupted from outside in a way that always works, and one that
    /// works sometimes is a promise bpd cannot keep. until it is done the thread
    /// answers nothing else — see [`bpd_core::Refusal::Busy`]
    pub fn let_be(&mut self, asking: &Asking) {
        if let Some(ticket) = asking.waiting
            && let Some(attached) = self
                .attached
                .iter_mut()
                .find(|attached| attached.session.id() == asking.session)
        {
            attached.let_go_of(ticket);
        }
    }

    /// whether the thread `stop` of `session` holds is still running what it was
    /// asked aside, which is when it refuses everything else
    #[must_use]
    pub fn answering(&self, session: SessionId, stop: u64) -> bool {
        self.attached
            .iter()
            .any(|attached| attached.session.id() == session && attached.asides.answering(stop))
    }

    /// the stops of `session` where something nobody was waiting for has
    /// finished since this was last asked, each having run the program's code
    pub fn finished_unwatched(&mut self, session: SessionId) -> Vec<u64> {
        self.attached
            .iter_mut()
            .find(|attached| attached.session.id() == session)
            .map(|attached| std::mem::take(&mut attached.asides.finished))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_to_what_nobody_asked_is_an_error_and_not_a_panic() {
        let mut asides = Asides::none();
        let error = asides
            .arrived(7, FromAgent::DebuggingChildren { on: true })
            .expect_err("nothing was out");
        assert!(
            matches!(&error, Error::UnexpectedEvent { event, .. } if event.contains("stop 7")),
            "{error}"
        );
    }
}
