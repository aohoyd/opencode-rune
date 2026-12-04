//! The composer's submit, as far as Rune's needs a lifecycle (`composer/machine.ts`
//! `ComposerSubmitState`): every other send leaves at once, but one pressed while a session is
//! still opening (`App::opening`, its page held on the old one) is held rather than dropped. It
//! goes through when the session has opened, and is cancelled, its words left in the composer,
//! when the draft changes first or the window goes elsewhere (`hold.changed`, `unmounted`).

use std::sync::Weak;
use rune::Tx;
use rune::machine::{Attempt, Effects, Seq};

use crate::send::SubmitMode;
use crate::{App, Route};

#[derive(Clone, Debug, Default)]
pub enum State {
    #[default]
    Idle,
    /// Enter (or ⌘⏎ / Alt+⏎) on `draft` in `route`'s composer while it opened.
    Held { attempt: Attempt, mode: SubmitMode, draft: String, route: Route, selection: Option<Weak<()>> },
}

#[derive(Default)]
pub struct Submit {
    pub state: State,
    seq: Seq,
}

pub enum Event {
    Pressed { mode: SubmitMode, draft: String, route: Route, selection: Option<Weak<()>> },
    /// What the window shows now, after a frame: the draft, the route, and whether the session
    /// still opens.
    Settled { draft: String, route: Route, opening: bool },
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    Submit { mode: SubmitMode },
}

impl Submit {
    pub fn step(&mut self, event: Event) -> Effects<Effect> {
        match (&self.state, event) {
            (State::Idle, Event::Pressed { mode, draft, route, selection }) => {
                self.state = State::Held { attempt: self.seq.next(), mode, draft, route, selection };
                Effects::none()
            }
            (State::Held { mode, draft, route, selection, .. }, Event::Settled { draft: now, route: at, opening }) => {
                if *draft != now || *route != at || selection.as_ref().is_some_and(|s| s.strong_count() == 0) {
                    self.state = State::Idle;
                    return Effects::none();
                }
                if opening {
                    return Effects::none();
                }
                let mode = *mode;
                self.state = State::Idle;
                Effects::one(Effect::Submit { mode })
            }
            _ => Effects::none(),
        }
    }
}

impl App {
    /// Holds a send pressed while the session opens. True when it was held.
    pub(crate) fn hold_submit(&mut self, mode: SubmitMode) -> bool {
        if self.opening.is_none() {
            return false;
        }
        self.hold_current_submit(mode, None);
        true
    }

    pub(crate) fn hold_current_submit(&mut self, mode: SubmitMode, selection: Option<Weak<()>>) {
        let event = Event::Pressed { mode, draft: self.composer.text.clone(), route: (*self.route).clone(), selection };
        self.queue.submit.step(event);
    }
}

/// Each frame: a held send goes through once the session has opened, or ends when its draft or
/// route changed. True when it went.
pub fn poll(s: &mut App, tx: &mut Tx) -> bool {
    if matches!(s.queue.submit.state, State::Idle) {
        return false;
    }
    let event = Event::Settled { draft: s.composer.text.clone(), route: (*s.route).clone(), opening: s.opening.is_some() || !crate::line_comments::saved::loaded(s.kernel.slots.get(&crate::line_comments::LINE_COMMENTS)) && matches!(&s.queue.submit.state, State::Held { selection: Some(_), .. }) };
    let mut sent = false;
    for effect in s.queue.submit.step(event) {
        let Effect::Submit { mode } = effect;
        s.submit_mode(mode, tx);
        sent = true;
    }
    sent
}
