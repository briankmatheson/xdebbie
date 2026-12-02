// SPDX-License-Identifier: GPL-3.0-or-later
use std::time::Duration;
// tokio's clock: the real one in the daemon, a paused, hand-advanced one in
// the simulated-LAN tests (discovery/sim.rs).
use tokio::time::Instant;
use uuid::Uuid;
use xdebbie_core::Term;

/// Election state for the Bully algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElectionState {
    /// Not participating in election (just started)
    Inactive,
    /// Normal operation, not leader
    Follower,
    /// Election in progress
    Election,
    /// This node is the leader
    Leader,
}

impl std::fmt::Display for ElectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inactive => write!(f, "INACTIVE"),
            Self::Follower => write!(f, "FOLLOWER"),
            Self::Election => write!(f, "ELECTION"),
            Self::Leader => write!(f, "LEADER"),
        }
    }
}

/// Election state machine
pub struct ElectionStateMachine {
    /// Current state
    state: ElectionState,
    /// Our node ID
    node_id: Uuid,
    /// Our current score
    score: f64,
    /// Time we entered current state
    state_entered: Instant,
    /// Last time we received a heartbeat from a leader
    last_leader_heartbeat: Option<Instant>,
    /// Current leader (if known)
    current_leader: Option<Uuid>,
    /// Election timeout
    election_timeout: Duration,
    /// Heartbeat timeout
    heartbeat_timeout: Duration,
    /// Votes received in current election
    votes_received: std::collections::HashSet<Uuid>,
    /// Sequence number for messages
    sequence: u64,
    /// The term this box leads in, or follows its leader in.
    term: Option<Term>,
    /// The UUID this box made when it last started an election: its term's
    /// id if it wins.
    candidate: Option<Uuid>,
    /// The highest term number this box has seen (its own included). A
    /// new term is one more; kept in `term_file` so a restart never goes
    /// back.
    max_seen: u64,
    term_file: Option<std::path::PathBuf>,
}

impl ElectionStateMachine {
    pub fn new(node_id: Uuid, election_timeout: Duration, heartbeat_timeout: Duration) -> Self {
        Self {
            state: ElectionState::Inactive,
            node_id,
            score: 0.0,
            state_entered: Instant::now(),
            last_leader_heartbeat: None,
            current_leader: None,
            election_timeout,
            heartbeat_timeout,
            votes_received: std::collections::HashSet::new(),
            sequence: 0,
            term: None,
            candidate: None,
            max_seen: 0,
            term_file: None,
        }
    }

    /// Keep the highest term number seen in `path` (read now, written on
    /// every rise). A file that does not parse is an error: starting from 0
    /// could reuse a term abe already follows.
    pub fn set_term_file(&mut self, path: std::path::PathBuf) -> anyhow::Result<()> {
        match std::fs::read_to_string(&path) {
            Ok(s) => {
                let v: serde_json::Value = serde_json::from_str(&s).map_err(|e| {
                    anyhow::anyhow!("{}: {e} (move it aside to start over)", path.display())
                })?;
                self.max_seen = v["max_seen"].as_u64().ok_or_else(|| {
                    anyhow::anyhow!(
                        "{}: no max_seen (move it aside to start over)",
                        path.display()
                    )
                })?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => anyhow::bail!("{}: {e}", path.display()),
        }
        self.term_file = Some(path);
        Ok(())
    }

    /// The term this box leads or follows in.
    pub fn term(&self) -> Option<&Term> {
        self.term.as_ref()
    }

    #[cfg(test)]
    pub fn max_seen(&self) -> u64 {
        self.max_seen
    }

    /// A term number heard of: never make one at or below it.
    fn seen(&mut self, n: u64) {
        if n <= self.max_seen {
            return;
        }
        self.max_seen = n;
        if let Some(p) = &self.term_file {
            let tmp = p.with_extension("json.tmp");
            let r = std::fs::write(&tmp, format!("{{\"max_seen\":{n}}}\n"))
                .and_then(|_| std::fs::rename(&tmp, p));
            if let Err(e) = r {
                tracing::error!(file = %p.display(), "keeping the highest term ({n}): {e}");
            }
        }
    }

    /// Take a new term: one more than any seen, with the UUID made when
    /// this box started its election (or a new one).
    fn new_term(&mut self) {
        let t = Term {
            number: self.max_seen + 1,
            id: self.candidate.take().unwrap_or_else(Uuid::new_v4),
        };
        self.seen(t.number);
        tracing::info!(term = %t, "leading in term {t}");
        self.term = Some(t);
    }

    pub fn state(&self) -> ElectionState {
        self.state
    }

    pub fn is_leader(&self) -> bool {
        self.state == ElectionState::Leader
    }

    pub fn current_leader(&self) -> Option<Uuid> {
        self.current_leader
    }

    pub fn next_sequence(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    pub fn update_score(&mut self, score: f64) {
        self.score = score;
    }

    /// Transition to a new state
    fn transition(&mut self, new_state: ElectionState) {
        if self.state != new_state {
            tracing::info!("Election state transition: {} -> {}", self.state, new_state);
            self.state = new_state;
            self.state_entered = Instant::now();

            if new_state == ElectionState::Election {
                self.votes_received.clear();
                self.votes_received.insert(self.node_id); // Vote for self
            }
        }
    }

    /// Start from inactive to follower
    pub fn activate(&mut self) {
        self.transition(ElectionState::Follower);
    }

    /// Start an election: this box's UUID for it, the term's id if it wins.
    pub fn start_election(&mut self) {
        self.candidate = Some(Uuid::new_v4());
        self.transition(ElectionState::Election);
    }

    /// Become leader, in a new term (already leading: the same one).
    pub fn become_leader(&mut self) {
        if self.state != ElectionState::Leader {
            self.new_term();
        }
        self.current_leader = Some(self.node_id);
        self.transition(ElectionState::Leader);
    }

    /// Step down from leader to follower
    pub fn step_down(&mut self) {
        if self.state == ElectionState::Leader {
            self.current_leader = None;
            self.term = None;
            self.transition(ElectionState::Follower);
        }
    }

    /// Received a heartbeat from a leader without a term (a daemon
    /// before 0.28; tests).
    #[cfg(test)]
    pub fn received_leader_heartbeat(&mut self, leader_id: Uuid, leader_score: f64) {
        self.received_leader_heartbeat_in(leader_id, leader_score, None)
    }

    /// Received a heartbeat from a leader, with its term.
    pub fn received_leader_heartbeat_in(
        &mut self,
        leader_id: Uuid,
        leader_score: f64,
        term: Option<Term>,
    ) {
        self.last_leader_heartbeat = Some(Instant::now());
        if let Some(t) = &term {
            let ours = self.term.as_ref().map_or(0, |o| o.number);
            self.seen(t.number);
            // Two leaders (a partition healed): whoever wins on score below
            // stays, but abe may already follow the other's term. Take one
            // above both, so the winner's is the newest.
            if self.state == ElectionState::Leader
                && leader_id != self.node_id
                && t.number >= ours
                && !self.outranked_by(leader_score, leader_id)
            {
                tracing::warn!(other = %leader_id, their = %t, "another leader in term {t}: staying, in a newer term");
                self.new_term();
            }
        }

        // If we see a higher-scored leader, follow them
        if leader_score > self.score || (leader_score == self.score && leader_id > self.node_id) {
            if self.current_leader != Some(leader_id) {
                tracing::info!(
                    "Recognized new leader: {} (score: {:.1})",
                    leader_id,
                    leader_score
                );
                self.current_leader = Some(leader_id);
            }
            if term.is_some() {
                self.term = term;
            }

            if self.state != ElectionState::Follower {
                self.transition(ElectionState::Follower);
            }
        }
        // If we have higher score, challenge them
        else if self.state != ElectionState::Leader && self.state != ElectionState::Election {
            tracing::info!(
                "Received heartbeat from lower-scored leader {} ({:.1} < {:.1}), starting election",
                leader_id,
                leader_score,
                self.score
            );
            self.start_election();
        }
    }

    /// Received an election proposal from another node
    pub fn received_election_propose(&mut self, proposer_id: Uuid, proposer_score: f64) -> bool {
        // If proposer has higher score, vote for them
        if proposer_score > self.score
            || (proposer_score == self.score && proposer_id > self.node_id)
        {
            tracing::debug!(
                "Voting for {} in election (score {:.1} > {:.1})",
                proposer_id,
                proposer_score,
                self.score
            );

            // Step down if we're leader; stop campaigning if we are a
            // candidate. Otherwise votes from boxes weaker than both of us
            // can give us a majority too, and two leaders come out of one
            // election.
            if self.state == ElectionState::Leader {
                self.step_down();
            } else if self.state == ElectionState::Election {
                self.transition(ElectionState::Follower);
            }
            // Give the better candidate a heartbeat timeout to win and say
            // so before we call another election.
            self.last_leader_heartbeat = Some(Instant::now());

            true // Vote for them
        } else {
            // We have the higher score: no vote. Run ourselves unless a
            // leader or a better candidate has been heard within the
            // heartbeat timeout; then the proposer will hear from them, and
            // a campaign of ours would only split the votes (a box needs
            // only to outrank half the cluster to collect a majority).
            let quiet = !self.heard_leader_recently();
            tracing::debug!(
                "Rejecting election proposal from {} (score {:.1} < {:.1}){}",
                proposer_id,
                proposer_score,
                self.score,
                if quiet { ", starting own election" } else { "" }
            );

            if self.state == ElectionState::Follower && quiet {
                self.start_election();
            }

            false // Don't vote for them
        }
    }

    /// Received a vote in current election
    pub fn received_vote(&mut self, voter_id: Uuid) {
        if self.state == ElectionState::Election {
            self.votes_received.insert(voter_id);
            tracing::debug!(
                "Received vote from {} ({} total votes)",
                voter_id,
                self.votes_received.len()
            );
        }
    }

    /// Check if we have enough votes to become leader (simple majority)
    pub fn has_majority(&self, total_nodes: usize) -> bool {
        if self.state != ElectionState::Election {
            return false;
        }

        let required_votes = (total_nodes / 2) + 1;
        self.votes_received.len() >= required_votes
    }

    /// Has a leader (or a better candidate we voted for) been heard within
    /// the heartbeat timeout?
    pub fn heard_leader_recently(&self) -> bool {
        self.last_leader_heartbeat
            .is_some_and(|t| t.elapsed() <= self.heartbeat_timeout)
    }

    /// Our score and id, as peers compare them.
    pub fn outranked_by(&self, score: f64, id: Uuid) -> bool {
        score > self.score || (score == self.score && id > self.node_id)
    }

    /// Check if leader heartbeat has timed out
    pub fn leader_heartbeat_timeout(&self) -> bool {
        if let Some(last_heartbeat) = self.last_leader_heartbeat {
            last_heartbeat.elapsed() > self.heartbeat_timeout
        } else {
            // No leader seen yet, should start election after activation
            self.state != ElectionState::Inactive
                && self.state_entered.elapsed() > self.heartbeat_timeout
        }
    }

    /// Check if election has timed out (no winner emerged)
    pub fn election_timeout(&self) -> bool {
        self.state == ElectionState::Election
            && self.state_entered.elapsed() > self.election_timeout
    }
}

/// Where a box keeps the highest term it has seen: beside its state file.
pub fn term_file(state_file: &std::path::Path) -> std::path::PathBuf {
    state_file.with_file_name("term.json")
}

/// A box that leads alone (no discovery engine): a new term from its term
/// file, kept there.
pub fn standalone_term(path: std::path::PathBuf) -> anyhow::Result<Term> {
    let mut sm = ElectionStateMachine::new(Uuid::new_v4(), Duration::ZERO, Duration::ZERO);
    sm.set_term_file(path)?;
    sm.become_leader();
    Ok(sm.term().cloned().expect("a leader has a term"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_state_transitions() {
        let node_id = Uuid::new_v4();
        let mut sm =
            ElectionStateMachine::new(node_id, Duration::from_secs(5), Duration::from_secs(3));

        assert_eq!(sm.state(), ElectionState::Inactive);

        sm.activate();
        assert_eq!(sm.state(), ElectionState::Follower);

        sm.start_election();
        assert_eq!(sm.state(), ElectionState::Election);

        sm.become_leader();
        assert_eq!(sm.state(), ElectionState::Leader);
        assert!(sm.is_leader());

        sm.step_down();
        assert_eq!(sm.state(), ElectionState::Follower);
        assert!(!sm.is_leader());
    }

    #[test]
    fn test_voting() {
        let node_id = Uuid::new_v4();
        let mut sm =
            ElectionStateMachine::new(node_id, Duration::from_secs(5), Duration::from_secs(3));

        sm.start_election();

        // Self vote
        assert_eq!(sm.votes_received.len(), 1);

        // Add more votes
        sm.received_vote(Uuid::new_v4());
        sm.received_vote(Uuid::new_v4());

        assert_eq!(sm.votes_received.len(), 3);
        assert!(sm.has_majority(5)); // 3 out of 5 is majority
        assert!(!sm.has_majority(10)); // 3 out of 10 is not majority
    }

    fn sm(rank: u8) -> ElectionStateMachine {
        let mut b = [0u8; 16];
        b[0] = rank;
        let mut sm = ElectionStateMachine::new(
            Uuid::from_bytes(b),
            Duration::from_secs(10),
            Duration::from_secs(5),
        );
        sm.update_score(100.0);
        sm.activate();
        sm
    }

    fn id(rank: u8) -> Uuid {
        let mut b = [0u8; 16];
        b[0] = rank;
        Uuid::from_bytes(b)
    }

    #[tokio::test(start_paused = true)]
    async fn equal_scores_break_ties_by_node_id() {
        let mut lo = sm(1);
        assert!(lo.received_election_propose(id(2), 100.0), "votes up");
        let mut hi = sm(3);
        assert!(!hi.received_election_propose(id(2), 100.0), "not down");
        assert!(hi.outranked_by(100.0, id(4)));
        assert!(!hi.outranked_by(100.0, id(2)));
        assert!(hi.outranked_by(100.5, id(1)));
    }

    #[tokio::test(start_paused = true)]
    async fn candidate_stands_down_for_a_better_one() {
        let mut c = sm(2);
        c.start_election();
        c.received_vote(id(1));
        assert!(c.received_election_propose(id(3), 200.0));
        assert_eq!(c.state(), ElectionState::Follower);
        // Votes that arrive late count for nothing now.
        c.received_vote(id(1));
        assert!(!c.has_majority(3));
        // And it gives the better candidate a heartbeat timeout.
        assert!(c.heard_leader_recently());
        assert!(!c.leader_heartbeat_timeout());
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(c.leader_heartbeat_timeout());
    }

    #[tokio::test(start_paused = true)]
    async fn leader_steps_down_for_a_better_proposal_or_leader() {
        let mut l = sm(2);
        l.become_leader();
        assert!(l.received_election_propose(id(3), 1e6));
        assert_eq!(l.state(), ElectionState::Follower);

        let mut l = sm(2);
        l.become_leader();
        l.received_leader_heartbeat(id(3), 1e6);
        assert_eq!(l.state(), ElectionState::Follower);
        assert_eq!(l.current_leader(), Some(id(3)));

        // A weaker leader is ignored by a leader...
        let mut l = sm(2);
        l.become_leader();
        l.received_leader_heartbeat(id(1), 1.0);
        assert!(l.is_leader());
        // ...and challenged by a follower.
        let mut f = sm(2);
        f.received_leader_heartbeat(id(1), 1.0);
        assert_eq!(f.state(), ElectionState::Election);
    }

    #[tokio::test(start_paused = true)]
    async fn weaker_proposal_starts_a_campaign_only_without_a_leader() {
        // Nobody heard: the better box runs.
        let mut f = sm(2);
        assert!(!f.received_election_propose(id(1), 1.0));
        assert_eq!(f.state(), ElectionState::Election);
        // A live leader: no campaign; the proposer will hear the leader.
        let mut f = sm(2);
        f.received_leader_heartbeat(id(3), 1e6);
        assert!(!f.received_election_propose(id(1), 1.0));
        assert_eq!(f.state(), ElectionState::Follower);
        // That leader went quiet: run.
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(!f.received_election_propose(id(1), 1.0));
        assert_eq!(f.state(), ElectionState::Election);
    }

    #[tokio::test(start_paused = true)]
    async fn timeouts() {
        let mut f = sm(1);
        assert!(!f.leader_heartbeat_timeout());
        tokio::time::advance(Duration::from_millis(5001)).await;
        assert!(f.leader_heartbeat_timeout(), "no leader since activation");
        f.start_election();
        assert!(!f.election_timeout());
        tokio::time::advance(Duration::from_millis(10001)).await;
        assert!(f.election_timeout());
        // An inactive machine never times out into an election.
        let i = ElectionStateMachine::new(id(1), Duration::from_secs(1), Duration::from_secs(1));
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(!i.leader_heartbeat_timeout());
    }

    #[test]
    fn majority_needs_an_election_and_half_plus_one() {
        let mut c = sm(1);
        assert!(!c.has_majority(1), "not campaigning");
        c.start_election();
        assert!(c.has_majority(1), "alone");
        assert!(!c.has_majority(2));
        c.received_vote(id(5));
        c.received_vote(id(5));
        assert!(c.has_majority(2) && c.has_majority(3) && !c.has_majority(4));
        c.become_leader();
        assert!(!c.has_majority(1));
    }

    #[test]
    fn sequence_rises() {
        let mut c = sm(1);
        let a = c.next_sequence();
        assert!(c.next_sequence() > a);
    }

    fn term_of(sm: &ElectionStateMachine) -> Term {
        sm.term().cloned().expect("a term")
    }

    #[test]
    fn a_leader_takes_a_term_above_any_seen_with_its_own_uuid() {
        let mut a = sm(5);
        a.activate();
        a.start_election();
        let made = a.candidate.unwrap();
        a.become_leader();
        let t = term_of(&a);
        assert_eq!((t.number, t.id), (1, made));
        // leading on: the same term
        a.become_leader();
        assert_eq!(term_of(&a), t);

        // a follower adopts the leader's term and remembers the number
        let mut b = sm(1);
        b.activate();
        let big = Term {
            number: 41,
            id: Uuid::new_v4(),
        };
        b.received_leader_heartbeat_in(id(5), 1e6, Some(big.clone()));
        assert_eq!(term_of(&b), big);
        assert_eq!(b.max_seen(), 41);
        // when it leads later, its term is newer than anything it saw
        b.start_election();
        b.become_leader();
        assert_eq!(term_of(&b).number, 42);
        assert_ne!(term_of(&b).id, big.id);
        // stepping down drops it
        b.step_down();
        assert_eq!(b.term(), None);
    }

    #[test]
    fn two_leaders_meet_the_winner_takes_a_newer_term() {
        // a outranks b; both led alone (a partition) and b got further
        let (mut a, mut b) = (sm(9), sm(1));
        for x in [&mut a, &mut b] {
            x.activate();
            x.start_election();
            x.become_leader();
        }
        let tb = Term {
            number: 7,
            id: term_of(&b).id,
        };
        b.term = Some(tb.clone());
        // a hears b: stays leader, in a term above b's
        a.received_leader_heartbeat_in(id(1), b.score, Some(tb.clone()));
        assert!(a.is_leader());
        assert_eq!(term_of(&a).number, 8);
        // b hears a: follows it, in a's term
        let ta = term_of(&a);
        b.received_leader_heartbeat_in(id(9), 1e9, Some(ta.clone()));
        assert!(!b.is_leader());
        assert_eq!(term_of(&b), ta);
    }

    #[test]
    fn the_highest_term_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let f = term_file(&dir.path().join("state.json"));
        assert_eq!(standalone_term(f.clone()).unwrap().number, 1);
        assert_eq!(standalone_term(f.clone()).unwrap().number, 2);
        let mut c = sm(3);
        c.set_term_file(f.clone()).unwrap();
        assert_eq!(c.max_seen(), 2);
        c.received_leader_heartbeat_in(
            id(9),
            1e9,
            Some(Term {
                number: 10,
                id: Uuid::new_v4(),
            }),
        );
        assert_eq!(standalone_term(f.clone()).unwrap().number, 11);
        // a file that does not parse is not quietly read as 0
        std::fs::write(&f, "{").unwrap();
        let e = standalone_term(f).unwrap_err().to_string();
        assert!(e.contains("move it aside"), "{e}");
    }
}
