use super::scan::Agent;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Working,
    Waiting,
    Idle,
    Unknown,
}
impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}
/// A subagent a session is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Subagent {
    /// The tool-use id of the call that launched it.
    pub call: String,
    /// Its agent type, as the launching call named it.
    pub kind: String,
    /// What it was asked to do, in the caller's few words.
    pub description: String,
}
impl Subagent {
    /// `Explore · Find the callers`, with whichever half is known.
    pub fn label(&self) -> String {
        let mut description: String = self.description.chars().take(48).collect();
        if description.len() < self.description.len() {
            description.push('…');
        }
        match (self.kind.is_empty(), description.is_empty()) {
            (false, false) => format!("{} · {description}", self.kind),
            (false, true) => self.kind.clone(),
            (true, false) => description,
            (true, true) => "subagent".into(),
        }
    }
}
/// Who handed a session its work, through agent-companion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Delegation {
    /// The delegating agent, when the bridge's parent is one Vigil reads.
    pub by: Option<String>,
    /// The delegating session.
    pub session: String,
    /// The subagent call in that session that owns the job, when it resolves.
    pub call: Option<String>,
}
/// One agent as a person sees it: who, where, doing what, and the helpers
/// working for it. A delegated job hangs under the session that delegated it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRow {
    pub provider: String,
    pub project: Option<String>,
    pub state: State,
    /// Set for a job whose delegating session is not a row to hang it under.
    pub delegated_by: Option<String>,
    /// The session could not be read; Vigil stays awake for it to be safe.
    pub uncertain: bool,
    #[serde(default)]
    pub helpers: Vec<Helper>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Helper {
    /// The companion running a delegated job; `None` for a subagent.
    pub provider: Option<String>,
    /// The job's folder, or what the subagent is and was asked to do.
    pub label: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct SessionActivity {
    pub provider: String,
    pub id: String,
    pub state: State,
    pub evidence: String,
    pub reason: String,
    pub foreground_wait: Option<String>,
    pub uncertain_demand: bool,
    /// The folder the session works in, when its native record names one.
    pub project: Option<String>,
    pub delegated: Option<Delegation>,
    /// Subagents the session is running, where its transcript shows them.
    pub subagents: Vec<Subagent>,
}
#[derive(Debug, Default, Clone, Serialize)]
pub struct ActivitySnapshot {
    pub sessions: Vec<SessionActivity>,
    pub detected_hosts: u32,
    pub wrappers: u32,
    pub vscode: bool,
    pub uncertain_providers: Vec<String>,
    pub transcript_bytes: usize,
}
impl ActivitySnapshot {
    fn count(&self, s: State) -> u32 {
        self.sessions.iter().filter(|v| v.state == s).count() as u32
    }
    pub fn working(&self) -> u32 {
        self.count(State::Working)
    }
    pub fn waiting(&self) -> u32 {
        self.count(State::Waiting)
    }
    pub fn idle(&self) -> u32 {
        self.count(State::Idle)
    }
    pub fn unknown(&self) -> u32 {
        self.count(State::Unknown)
    }
    /// Providers with activity that could not be read as working or not.
    fn uncertain_names(&self) -> Vec<String> {
        let mut providers = self.uncertain_providers.clone();
        providers.extend(
            self.sessions
                .iter()
                .filter(|s| s.uncertain_demand)
                .map(|s| s.provider.clone()),
        );
        providers.sort();
        providers.dedup();
        providers
    }
    pub fn uncertain(&self) -> u32 {
        self.uncertain_names().len() as u32
    }
    /// Everything asking for a hold, named, for the log: a count alone cannot
    /// say why the Mac stayed awake.
    pub fn demand_sources(&self) -> Vec<String> {
        let mut working: Vec<_> = self
            .sessions
            .iter()
            .filter(|s| s.state == State::Working)
            .map(|s| format!("working:{}", s.provider))
            .collect();
        working.sort();
        working.dedup();
        working.extend(
            self.uncertain_names()
                .iter()
                .map(|provider| format!("uncertain:{provider}")),
        );
        if self.wrappers > 0 {
            working.push(format!("wrappers:{}", self.wrappers));
        }
        if self.vscode {
            working.push("vscode".into());
        }
        working
    }
    pub fn demand(&self) -> u32 {
        self.working() + self.uncertain() + self.wrappers + u32::from(self.vscode)
    }
    pub fn provider_state(&self, a: Agent) -> &'static str {
        let sessions: Vec<_> = self
            .sessions
            .iter()
            .filter(|s| s.provider == a.token())
            .collect();
        if sessions.iter().any(|s| s.state == State::Working) {
            "working"
        } else if sessions.iter().any(|s| s.state == State::Unknown)
            || self.uncertain_providers.iter().any(|s| s == a.token())
        {
            "unknown"
        } else if sessions.iter().any(|s| s.state == State::Waiting) {
            "waiting"
        } else if !sessions.is_empty() {
            "idle"
        } else {
            "none"
        }
    }
    /// The sessions as a tree of agents and their helpers, for display. Counts
    /// and demand stay on the flat sessions: a nested job is still an agent
    /// working.
    pub fn rows(&self) -> Vec<AgentRow> {
        let host = |s: &SessionActivity| {
            let d = s.delegated.as_ref()?;
            self.sessions.iter().position(|r| {
                r.id == d.session
                    && r.delegated.is_none()
                    && d.by.as_ref().is_none_or(|by| *by == r.provider)
            })
        };
        let job = |s: &SessionActivity| Helper {
            provider: Some(s.provider.clone()),
            label: s.project.clone().unwrap_or_default(),
        };
        let mut rows = Vec::new();
        for (at, root) in self.sessions.iter().enumerate() {
            if host(root).is_some() {
                continue;
            }
            let mut jobs: Vec<_> = self
                .sessions
                .iter()
                .filter(|s| host(s) == Some(at))
                .collect();
            let mut helpers = Vec::new();
            if root.state == State::Working {
                for subagent in &root.subagents {
                    // The job a subagent drives says more than the subagent.
                    let owned = jobs.iter().position(|j| {
                        j.delegated.as_ref().and_then(|d| d.call.as_ref()) == Some(&subagent.call)
                    });
                    helpers.push(match owned {
                        Some(at) => job(jobs.remove(at)),
                        None => Helper {
                            provider: None,
                            label: subagent.label(),
                        },
                    });
                }
            }
            helpers.extend(jobs.into_iter().map(job));
            rows.push(AgentRow {
                provider: root.provider.clone(),
                project: root.project.clone(),
                state: root.state,
                delegated_by: root.delegated.as_ref().and_then(|d| d.by.clone()),
                uncertain: root.uncertain_demand,
                helpers,
            });
        }
        rows
    }
    pub(crate) fn insert(&mut self, s: SessionActivity) {
        if let Some(old) = self
            .sessions
            .iter_mut()
            .find(|v| v.provider == s.provider && v.id == s.id)
        {
            let rank = |s: State| match s {
                State::Working => 3,
                State::Unknown => 2,
                State::Waiting => 1,
                State::Idle => 0,
            };
            if old.state == State::Unknown {
                old.uncertain_demand |= s.uncertain_demand;
            }
            if old.foreground_wait.is_none() {
                old.foreground_wait = s.foreground_wait.clone();
            }
            // Either row may be the one that knows where and for whom.
            let project = old.project.take().or(s.project.clone());
            let delegated = old.delegated.take().or(s.delegated.clone());
            let subagents = match std::mem::take(&mut old.subagents) {
                known if !known.is_empty() => known,
                _ => s.subagents.clone(),
            };
            if rank(s.state) > rank(old.state) {
                *old = s;
            }
            old.project = project;
            old.delegated = delegated;
            old.subagents = subagents;
        } else {
            self.sessions.push(s);
        }
    }
}
