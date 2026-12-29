//! Survival objectives stay separate from the movement used to carry them out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Objective {
    #[default]
    Manual,
    Respawn,
    Escape,
    Defend,
    RecoverHealth,
    RecoverItems,
    EquipWeapon,
    SecureShelter,
    StockFood,
    ImproveTools,
    Rest,
    BuildHome,
    StoreSupplies,
    CookFood,
    TendCrops,
}

impl Objective {
    pub fn id(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Respawn => "respawn",
            Self::Escape => "escape",
            Self::Defend => "defend",
            Self::RecoverHealth => "recover_health",
            Self::RecoverItems => "recover_items",
            Self::EquipWeapon => "equip_weapon",
            Self::SecureShelter => "secure_shelter",
            Self::StockFood => "stock_food",
            Self::ImproveTools => "improve_tools",
            Self::Rest => "rest_at_refuge",
            Self::BuildHome => "build_home",
            Self::StoreSupplies => "store_supplies",
            Self::CookFood => "cook_food",
            Self::TendCrops => "tend_crops",
        }
    }
}

impl super::Gear {
    pub(super) fn pursue(&mut self, objective: Objective, reason: &'static str) {
        // Every owner change that displaces a recorded job is logged with
        // the displaced action and its task id; nothing takes the tick
        // silently. Emergency objectives preempt the same way, with their
        // reason recorded as the preemption cause.
        if self.objective != objective
            && let Some(job) = self.jobs.active.as_ref().filter(|job| {
                job.state != "interrupted"
                    && job.objective != objective.id()
                    && job.objective != self.objective.id()
            })
        {
            let (displaced, task_id, job_reason) = (
                job.objective.clone(),
                format!("{}@{}", job.objective, job.started),
                job.reason.clone(),
            );
            self.events.push(serde_json::json!({
                "kind": "action_preempted",
                "reason": reason,
                "preempting_objective": objective.id(),
                "displaced_action": displaced,
                "displaced_reason": job_reason,
                "task_id": task_id,
            }));
            tracing::info!(
                displaced_action = %displaced,
                task_id = %task_id,
                preempting = objective.id(),
                reason,
                "Action preempted by another tick owner"
            );
        }
        self.jobs.select(objective, reason);
        if self.objective != objective || self.objective_reason != reason {
            self.events
                .push(serde_json::json!({"kind":"objective_changed",
                "from":self.objective.id(),"objective":objective.id(),"reason":reason}));
            self.objective = objective;
            self.objective_reason = reason;
        }
    }
}

/// A persistent work order survives interruptions; only observed outcomes complete it.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Jobs {
    pub active: Option<Job>,
    pub starter: super::starter::Stage,
    #[serde(alias = "completed")]
    pub history: Vec<Job>,
    pub interruption: Option<String>,
    pub loss_recovery_until: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Job {
    pub objective: String,
    pub state: String,
    pub reason: String,
    pub destination: Option<[f32; 3]>,
    pub next_action: String,
    pub started: u64,
    pub last_progress: u64,
    pub required_item: Option<String>,
    pub required_count: u32,
}

impl Jobs {
    pub fn recovering_losses(&self) -> bool {
        self.loss_recovery_until > super::super::progress::stamp()
    }

    fn select(&mut self, objective: Objective, reason: &str) {
        let interruption = matches!(
            objective,
            Objective::Manual
                | Objective::Respawn
                | Objective::Escape
                | Objective::Defend
                | Objective::RecoverHealth
                | Objective::RecoverItems
        );
        if interruption {
            self.interruption = Some(reason.into());
            if let Some(job) = &mut self.active {
                job.state = "interrupted".into();
            }
            return;
        }
        self.interruption = None;
        // A blocked home job may fall back to food, tools and rest; the recorded
        // home state is retained and the job can be retried after a cooldown.
        if self
            .active
            .as_ref()
            .is_some_and(|j| j.objective == "build_home" && j.state != "blocked")
            && matches!(
                objective,
                Objective::CookFood
                    | Objective::StoreSupplies
                    | Objective::StockFood
                    | Objective::ImproveTools
                    | Objective::TendCrops
            )
        {
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|j| j.objective == objective.id())
        {
            if let Some(job) = &mut self.active {
                if job.state != "blocked" {
                    job.state = "active".into();
                }
            }
            return;
        }
        // Selecting another prerequisite is not evidence that the previous one finished.
        if let Some(mut previous) = self.active.take() {
            if previous.state != "complete" {
                previous.state = "interrupted".into();
            }
            self.history.push(previous);
            if self.history.len() > 64 {
                self.history.remove(0);
            }
        }
        let now = super::super::progress::stamp();
        self.active = Some(Job {
            objective: objective.id().into(),
            state: "planned".into(),
            reason: reason.into(),
            destination: None,
            next_action: String::new(),
            started: now,
            last_progress: now,
            required_item: None,
            required_count: 0,
        });
    }
    pub fn block(&mut self, reason: &str) {
        if let Some(job) = &mut self.active {
            job.state = "blocked".into();
            job.reason = reason.into();
        }
    }
    pub fn confirmed(&mut self) {
        if let Some(job) = &mut self.active {
            job.last_progress = super::super::progress::stamp();
            job.state = "active".into();
        }
    }
}
