//! Gets what other nodes offer, such as what was pushed there or a patch.

use gittorrent_core::chunks::PackId;
use gittorrent_core::records::{RepoId, State};
use gittorrent_net::protocol::{self, Error, Offered};
use gittorrent_net::swarm::{self, Waits};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

use crate::observe::ObservedStream;
use crate::readable::split_signed;
use crate::{Pack, Shared, collect};

/// What it does with something that it was given.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Takes {
    /// Offers it to others, like any honest peer.
    PassesOn,
    /// Never tells anyone that it has it.
    Keeps,
}

impl Shared {
    /// Answers an offer that came over this connection. Without `takes`, it never accepts one.
    pub(crate) async fn take<S>(
        &self,
        mut stream: ObservedStream<S>,
        id: RepoId,
        offered: Offered,
        takes: Option<Takes>,
        waits: Waits,
    ) -> Result<(), Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let takes = takes.filter(|_| self.lacks(offered));
        protocol::answer_offer(&mut stream, takes.is_some()).await?;
        let Some(takes) = takes else {
            return Ok(());
        };
        // From now on, the other node answers.
        stream.expect_answers();
        let (what, records, patch, packs) = match offered {
            Offered::State(_) => {
                let request = protocol::request_records(&mut stream, id);
                let (records, state) = swarm::in_time(waits, request).await?;
                let what = format!("the official state number {}", state.number);
                (what, Some(records), None, state.packs)
            }
            Offered::Patch(patch) => {
                let request = protocol::request_patch(&mut stream, id, patch);
                let (signed, record) = swarm::in_time(waits, request).await?;
                let what = format!("the patch {patch}");
                (what, None, Some((patch, signed)), vec![record.pack])
            }
        };
        let packs = self.receive(&mut stream, &packs, waits).await?;
        let then = match takes {
            Takes::PassesOn => "so others can get it from this peer too",
            Takes::Keeps => "but never tells others that it has it",
        };
        self.log
            .say(&format!("Took {what} that a node offered, {then}."));
        if takes == Takes::PassesOn {
            let mut repo = self.repo.lock().unwrap();
            repo.packs.extend(packs);
            repo.patches.extend(patch);
            if let Some(records) = records {
                repo.records = records;
            }
        }
        Ok(())
    }

    fn lacks(&self, offered: Offered) -> bool {
        let repo = self.repo.lock().unwrap();
        match offered {
            Offered::State(number) => split_signed(&repo.records.state)
                .is_some_and(|(_, state): (_, State)| state.number < number),
            Offered::Patch(patch) => repo.patches.iter().all(|(id, _)| *id != patch),
        }
    }

    /// Gets those of the packs that it doesn't have yet.
    async fn receive<S>(
        &self,
        stream: &mut ObservedStream<S>,
        packs: &[PackId],
        waits: Waits,
    ) -> Result<Vec<Pack>, Error>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let mut missing = packs.to_vec();
        missing.retain(|&pack| self.with_pack(pack, |_| ()).is_none());
        let (sender, pieces) = mpsc::channel(1);
        let receive = async {
            let received = swarm::receive_packs(stream, &missing, waits, &sender).await;
            drop(sender);
            received
        };
        let (received, packs) = tokio::join!(receive, collect(pieces));
        received?;
        Ok(packs?)
    }
}
