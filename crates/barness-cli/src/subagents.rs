use barness_server::Event;

use crate::page::Page;
use crate::transcript::{Piece, Tone, Transcript, printable};

struct Subagent {
    session: i64,
    description: String,
    is_working: bool,
    transcript: Transcript,
    page: Page,
}

#[derive(Default)]
pub struct Subagents {
    started: Vec<Subagent>,
    watched: Option<usize>,
}

impl Subagents {
    pub fn start(&mut self, session: i64, description: &str, prompt: &str) {
        let mut page = Page::default();
        let prompt = format!("> {}\n\n", printable(prompt));
        page.print(vec![Piece::new(Tone::Prompt, prompt)]);
        self.started.push(Subagent {
            session,
            description: printable(description).replace('\n', " "),
            is_working: true,
            transcript: Transcript::new(),
            page,
        });
    }

    pub fn show(&mut self, session: i64, event: &Event) {
        if let Some(subagent) = self.find(session) {
            subagent.page.show(&mut subagent.transcript, event);
        }
    }

    pub fn finish(&mut self, session: i64, problem: Option<&str>) {
        if let Some(subagent) = self.find(session) {
            subagent.finish(problem);
        }
    }

    pub fn finish_all(&mut self, problem: &str) {
        for subagent in self.started.iter_mut().filter(|agent| agent.is_working) {
            subagent.finish(Some(problem));
        }
    }

    pub fn working(&self) -> usize {
        self.started.iter().filter(|agent| agent.is_working).count()
    }

    pub fn watch_next(&mut self) {
        let next = self.watched.map_or(0, |watched| watched + 1);
        self.watched = (next < self.started.len()).then_some(next);
    }

    pub fn stop_watching(&mut self) -> bool {
        self.watched.take().is_some()
    }

    pub fn watched_page(&mut self) -> Option<&mut Page> {
        self.watched.map(|watched| &mut self.started[watched].page)
    }

    pub fn status(&self) -> Option<String> {
        let watched = self.watched?;
        let subagent = &self.started[watched];
        let state = match subagent.is_working {
            true => "working",
            false => "done",
        };
        Some(format!(
            "subagent {} of {} · {state} · esc to go back · tab for next · {}",
            watched + 1,
            self.started.len(),
            subagent.description
        ))
    }

    fn find(&mut self, session: i64) -> Option<&mut Subagent> {
        self.started
            .iter_mut()
            .find(|subagent| subagent.session == session)
    }
}

impl Subagent {
    fn finish(&mut self, problem: Option<&str>) {
        self.is_working = false;
        self.page.stop_calls();
        self.page.print(self.transcript.finish());
        if let Some(problem) = problem {
            let problem = format!("{}\n", printable(problem));
            self.page.print(vec![Piece::new(Tone::Error, problem)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watching_steps_through_every_subagent_and_back() {
        let mut subagents = Subagents::default();
        subagents.watch_next();
        assert_eq!(subagents.status(), None);
        subagents.start(7, "read\nit", "go");
        subagents.start(8, "test it", "go");
        subagents.finish(7, None);
        assert_eq!(subagents.working(), 1);
        subagents.watch_next();
        let status = subagents.status().unwrap();
        assert!(status.starts_with("subagent 1 of 2 · done") && status.ends_with("read it"));
        subagents.watch_next();
        assert!(
            subagents
                .status()
                .unwrap()
                .starts_with("subagent 2 of 2 · working")
        );
        subagents.watch_next();
        assert!(subagents.watched_page().is_none());
        subagents.watch_next();
        assert!(subagents.stop_watching() && !subagents.stop_watching());
        subagents.finish_all("stopped");
        assert_eq!(subagents.working(), 0);
    }
}
