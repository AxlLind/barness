use tokio::task::JoinError;
use tokio_util::task::JoinMap;

pub(crate) const STOPPED: &str = "the work was stopped before this report was delivered; \
                                  any changes the subagent made are still there";

#[derive(Debug, PartialEq)]
pub(crate) struct Finished {
    pub(crate) session: i64,
    pub(crate) description: String,
    pub(crate) result: Result<String, String>,
}

#[derive(Default)]
pub(crate) struct Subagents {
    running: JoinMap<(i64, String), Result<String, String>>,
}

impl Subagents {
    pub(crate) fn count(&self) -> usize {
        self.running.len()
    }

    pub(crate) fn start(
        &mut self,
        session: i64,
        description: String,
        work: impl Future<Output = Result<String, String>> + Send + 'static,
    ) {
        self.running.spawn((session, description), work);
    }

    pub(crate) fn try_next(&mut self) -> Option<Finished> {
        self.running.try_join_next().map(finished)
    }

    pub(crate) async fn next(&mut self) -> Option<Finished> {
        self.running.join_next().await.map(finished)
    }

    pub(crate) async fn stop(&mut self) -> Vec<Finished> {
        self.running.abort_all();
        let mut stopped = Vec::new();
        while let Some(finished) = self.next().await {
            stopped.push(finished);
        }
        stopped
    }
}

fn finished(
    ((session, description), joined): ((i64, String), Result<Result<String, String>, JoinError>),
) -> Finished {
    Finished {
        session,
        description,
        result: joined.unwrap_or_else(|error| match error.is_cancelled() {
            true => Err(STOPPED.into()),
            false => Err("it crashed".into()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_crash_is_reported_like_any_other_failure() {
        let mut subagents = Subagents::default();
        subagents.start(7, "parse".into(), async { panic!("expected by this test") });
        let finished = subagents.next().await.unwrap();
        assert_eq!(
            (finished.session, finished.description.as_str()),
            (7, "parse")
        );
        assert!(finished.result.is_err());
        assert_eq!(subagents.count(), 0);
        assert_eq!(subagents.next().await, None);
    }

    #[tokio::test]
    async fn stopping_keeps_the_reports_that_were_already_finished() {
        let mut subagents = Subagents::default();
        subagents.start(7, "done".into(), async { Ok("found".into()) });
        subagents.start(8, "slow".into(), std::future::pending());
        tokio::task::yield_now().await;
        let mut stopped = subagents.stop().await;
        stopped.sort_by_key(|finished| finished.session);
        let results: Vec<_> = stopped
            .into_iter()
            .map(|finished| finished.result)
            .collect();
        assert_eq!(results, [Ok("found".into()), Err(STOPPED.into())]);
    }
}
