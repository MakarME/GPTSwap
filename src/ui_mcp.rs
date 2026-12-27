use super::*;

impl App {
    pub(super) fn mcp_request(&mut self, request: Value) -> Value {
        if !self.prefs.mcp_enabled {
            return mcp::disabled();
        }
        if self.update.installing() {
            return mcp::updating();
        }
        self.expire_lease();
        let Some(name) = request["tool"].as_str() else {
            return mcp::failure("invalid_arguments", "Missing tool name.");
        };
        let owner = request["client_id"].as_str().unwrap_or_default();
        if owner.len() != 48 || !owner.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return mcp::failure("invalid_client", "Invalid local MCP client identifier.");
        }
        match mcp::parse(name, request["args"].clone()) {
            Ok(Tool::List) => self.mcp_accounts(),
            Ok(Tool::Acquire(args)) => self.acquire(owner, args, true),
            Ok(Tool::Select(args)) => self.acquire(owner, args, false),
            Ok(Tool::Status(id)) => self.mcp_status(id.as_deref()),
            Ok(Tool::Renew(id, ttl)) => {
                let Some(lease) = self.lease.as_mut().filter(|lease| lease.id == id) else {
                    return missing_lease();
                };
                if matches!(lease.state, LeaseState::Cancelling | LeaseState::Failed) {
                    return mcp::failure("lease_inactive", "This lease can no longer be renewed.");
                }
                lease.expires = Instant::now() + Duration::from_secs(ttl);
                json!({"ok":true,"lease":lease.status(true)})
            }
            Ok(Tool::Release(id)) => {
                if !self.lease.as_ref().is_some_and(|lease| lease.id == id) {
                    return missing_lease();
                }
                self.release_lease()
            }
            Ok(Tool::Refresh(account)) => self.mcp_refresh(account.as_deref()),
            Err(error) => error,
        }
    }

    fn mcp_accounts(&self) -> Value {
        let now = model::now();
        let result: io::Result<Vec<_>> = self
            .accounts
            .iter()
            .map(|account| {
                let key = account.key();
                let mut data =
                    mcp::public_account(account, self.active.as_deref() == Some(&key), now)?;
                data["last_check_note"] = json!(
                    self.retries
                        .get(&key)
                        .map(|retry| retry.note)
                        .filter(|note| !note.is_empty())
                );
                Ok(data)
            })
            .collect();
        let Ok(accounts) = result else {
            return mcp::failure(
                "account_id_unavailable",
                "Windows could not create opaque account identifiers.",
            );
        };
        let available = accounts
            .iter()
            .filter(|account| account["available"] == true)
            .count();
        let deactivated = self
            .accounts
            .iter()
            .filter(|account| account.deactivated_at().is_some())
            .count();
        let disabled = self
            .accounts
            .iter()
            .filter(|account| account.is_disabled())
            .count();
        let active_id = accounts
            .iter()
            .find(|account| account["active"] == true)
            .and_then(|account| account["account_id"].as_str());
        json!({"ok":true,"accounts":accounts,"account_count":accounts.len(),"deactivated_count":deactivated,"disabled_count":disabled,
            "active_account_id":active_id,"available_count":available,
            "desktop_slots":1,"reserved":self.mcp_reserved(),"selection_policy":if self.prefs.balance_limits {"balanced"}else{"five_hour"}})
    }

    fn mcp_status(&self, id: Option<&str>) -> Value {
        if let Some(id) = id
            && !self.lease.as_ref().is_some_and(|lease| lease.id == id)
        {
            return missing_lease();
        }
        let activity = match self.job.as_ref().map(|job| job.kind) {
            Some(Job::Switch) => "switching",
            Some(Job::Ping) => "refreshing",
            Some(Job::VerifyPhone) => "phone_verification",
            Some(Job::Background) => "background_check",
            None if matches!(self.queued, Some(Request::Ping(_))) => "refresh_queued",
            None if matches!(self.queued, Some(Request::VerifyPhone(_))) => {
                "phone_verification_queued"
            }
            None if self.queued.is_some() => "switch_queued",
            None => "idle",
        };
        let account_id = self
            .active
            .as_ref()
            .filter(|key| self.accounts.iter().any(|a| a.key() == **key))
            .and_then(|key| crypto::account_id(key).ok());
        json!({"ok":true,"activity":activity,"desktop_account_id":account_id,"desktop_identity_checked":self.active_checked,
            "lease":self.lease.as_ref().map(|lease| lease.status(id.is_some())),
            "last_refresh_at_unix":self.refresh_finished_at,"desktop_slots":1})
    }

    fn acquire(&mut self, owner: &str, args: mcp::Acquire, requires_quota: bool) -> Value {
        if let Some(lease) = &self.lease {
            if lease.owner == owner && lease.task_id == args.task_id {
                if args
                    .account_id
                    .as_ref()
                    .is_some_and(|id| id != &lease.account_id)
                    || requires_quota != lease.requires_quota
                    || (requires_quota
                        && (args.min_five_hour_percent != lease.min_five_hour_percent
                            || args.min_weekly_percent != lease.min_weekly_percent))
                {
                    return mcp::failure(
                        "task_id_conflict",
                        "Release this task's reservation before selecting a different account or changing its quota requirements.",
                    );
                }
                return json!({"ok":true,"lease":lease.status(true)});
            }
            if lease.blocks_switch() {
                return json!({"ok":false,"code":"desktop_reserved","message":"Another task holds the Desktop reservation.",
                    "lease":lease.status(false)});
            }
        }
        if self.interactive() {
            return mcp::failure(
                "operation_in_progress",
                "Wait for the current GPTSwap operation.",
            );
        }
        if self.accounts.is_empty() {
            return mcp::failure("no_accounts", "There are no saved accounts in GPTSwap.");
        }
        if !self.active_checked {
            return mcp::failure(
                "initializing",
                "GPTSwap is checking the active Desktop identity. Retry shortly.",
            );
        }
        let now = model::now();
        if let Some(account_id) = args.account_id.as_deref()
            && let Ok(Some(account)) = mcp::account_by_id(&self.accounts, account_id)
        {
            if account.is_disabled() {
                return mcp::failure(
                    "account_disabled",
                    "The selected account is disabled in GPTSwap.",
                );
            }
            if account.deactivated_at().is_some() {
                return mcp::failure(
                    "account_deactivated",
                    "OpenAI reported that the selected account was deleted or deactivated.",
                );
            }
        }
        let selected = if requires_quota {
            mcp::select(
                &self.accounts,
                &args,
                self.active.as_deref(),
                self.prefs.balance_limits,
                now,
            )
        } else {
            mcp::account_by_id(
                &self.accounts,
                args.account_id.as_deref().unwrap_or_default(),
            )
        };
        let account = match selected {
            Ok(Some(account)) => account,
            Ok(None) if !requires_quota => {
                return mcp::failure(
                    "account_not_found",
                    "That account_id is not in list_accounts.",
                );
            }
            Ok(None) => {
                let next = self
                    .accounts
                    .iter()
                    .filter_map(Account::current_usage)
                    .flat_map(Usage::reset_times)
                    .filter(|&at| at > now)
                    .min();
                return json!({"ok":false,"code":"no_eligible_account",
                    "message":"No confirmed account meets both quota thresholds. Use list_accounts or refresh_limits.",
                    "next_known_reset_at_unix":next});
            }
            Err(_) => {
                return mcp::failure(
                    "account_id_unavailable",
                    "Windows could not look up the account.",
                );
            }
        };
        let key = account.key();
        let active = self.active.as_deref() == Some(&key);
        let (Ok(lease_id), Ok(account_id)) = (crypto::lease_id(), crypto::account_id(&key)) else {
            return mcp::failure("lease_unavailable", "Windows could not create the lease.");
        };
        let state =
            if active && requires_quota && mcp::fresh_active_usage(account.current_usage(), now) {
                LeaseState::Ready
            } else if active {
                LeaseState::Checking
            } else {
                LeaseState::Switching
            };
        self.lease = Some(Lease {
            id: lease_id,
            owner: owner.to_owned(),
            task_id: args.task_id,
            key: key.clone(),
            account_id,
            expires: Instant::now() + Duration::from_secs(args.ttl_seconds),
            state,
            min_five_hour_percent: args.min_five_hour_percent,
            min_weekly_percent: args.min_weekly_percent,
            requires_quota,
            error: None,
            error_detail: None,
        });
        match state {
            LeaseState::Ready => self.status(tr(
                "Account reserved by MCP.",
                "Аккаунт зарезервирован через MCP.",
            )),
            LeaseState::Checking => {
                self.next_active = Instant::now();
                self.status(tr(
                    "Checking quota for the MCP reservation…",
                    "Проверяю лимиты для брони MCP…",
                ));
            }
            _ => self.enqueue(
                Request::Switch {
                    key,
                    force: false,
                    source: super::SwitchSource::Mcp,
                },
                tr(
                    "Preparing an MCP switch…",
                    "Готовлю переключение по запросу MCP…",
                ),
            ),
        }
        json!({"ok":true,"lease":self.lease.as_ref().unwrap().status(true)})
    }

    fn mcp_refresh(&mut self, id: Option<&str>) -> Value {
        if self.interactive() {
            return mcp::failure(
                "operation_in_progress",
                "Wait until the current switch or refresh completes.",
            );
        }
        let keys = self
            .accounts
            .iter()
            .filter(|a| {
                !a.is_disabled()
                    && id.map_or_else(
                        || a.eligible(),
                        |id| crypto::account_id(&a.key()).is_ok_and(|value| value == id),
                    )
            })
            .map(Account::key)
            .collect::<Vec<_>>();
        if keys.is_empty() {
            if let Some(id) = id
                && let Ok(Some(account)) = mcp::account_by_id(&self.accounts, id)
                && account.is_disabled()
            {
                return mcp::failure(
                    "account_disabled",
                    "The selected account is disabled in GPTSwap.",
                );
            }
            if id.is_none() && !self.accounts.is_empty() {
                return mcp::failure(
                    "no_accessible_accounts",
                    "No enabled, accessible accounts are available to refresh.",
                );
            }
            return mcp::failure(
                "account_not_found",
                "No matching saved account for this refresh.",
            );
        }
        let count = keys.len();
        self.enqueue(
            Request::Ping(keys),
            tr(
                "Preparing to check quota for MCP…",
                "Готовлю проверку лимитов по запросу MCP…",
            ),
        );
        json!({"ok":true,"state":"refresh_queued","account_count":count})
    }

    pub(super) fn mcp_reserved(&self) -> bool {
        self.lease.as_ref().is_some_and(Lease::blocks_switch)
    }

    pub(super) fn lease_deadline(&self) -> Option<Instant> {
        self.lease
            .as_ref()
            .filter(|lease| !matches!(lease.state, LeaseState::Failed | LeaseState::Cancelling))
            .map(|lease| lease.expires)
    }

    pub(super) fn expire_lease(&mut self) {
        if self
            .lease_deadline()
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            self.revoke_lease();
        }
    }

    pub(super) fn revoke_lease(&mut self) {
        if self.lease.is_some() {
            let _ = self.release_lease();
            if let Some(lease) = self.lease.as_mut() {
                // A committed restart still owns the slot until it finishes.
                lease.state = LeaseState::Cancelling;
            }
        }
    }

    pub(super) fn release_lease(&mut self) -> Value {
        let Some(lease) = self.lease.as_mut() else {
            return missing_lease();
        };
        if lease.state == LeaseState::Cancelling {
            return json!({"ok":true,"state":"cancelling"});
        }
        if matches!(
            lease.state,
            LeaseState::Waiting | LeaseState::Switching | LeaseState::Verification
        ) {
            if matches!(self.queued.as_ref(), Some(Request::Switch { key, .. }) if key == &lease.key)
            {
                self.queued = None;
            } else if let Some(job) = self.job.as_ref().filter(|job| job.kind == Job::Switch) {
                if !job.cancel.request() {
                    return mcp::failure(
                        "switch_committed",
                        "Desktop restart is underway. Release again after it completes.",
                    );
                }
                lease.state = LeaseState::Cancelling;
                self.status(tr(
                    "Cancelling the MCP switch…",
                    "Отменяю переключение MCP…",
                ));
                return json!({"ok":true,"state":"cancelling"});
            }
        }
        self.lease = None;
        self.status(tr("MCP reservation released.", "Бронь MCP снята."));
        json!({"ok":true,"state":"released"})
    }

    pub(super) fn mcp_switch_finished(
        &mut self,
        key: &str,
        result: &io::Result<session::SwitchOutcome>,
    ) {
        let Some(lease) = self.lease.as_mut().filter(|lease| lease.key == key) else {
            return;
        };
        if lease.state == LeaseState::Cancelling {
            self.lease = None;
            return;
        }
        match result {
            Ok(outcome) => {
                lease.state = LeaseState::Checking;
                if outcome.checked || !lease.requires_quota {
                    self.mcp_verify_account();
                }
            }
            Err(error) => {
                fail(
                    lease,
                    match error.kind() {
                        _ if session::is_account_deactivated(error) => "account_deactivated",
                        io::ErrorKind::Interrupted => "switch_cancelled",
                        io::ErrorKind::PermissionDenied => "login_blocked",
                        _ => "switch_failed",
                    },
                );
                lease.error_detail = session::connection_detail(error);
            }
        }
    }

    pub(super) fn mcp_verify_account(&mut self) {
        let Some(lease) = self
            .lease
            .as_mut()
            .filter(|lease| matches!(lease.state, LeaseState::Checking | LeaseState::Ready))
        else {
            return;
        };
        if self
            .accounts
            .iter()
            .any(|a| a.key() == lease.key && a.is_disabled())
        {
            fail(lease, "account_disabled");
            return;
        }
        if self
            .accounts
            .iter()
            .any(|a| a.key() == lease.key && a.deactivated_at().is_some())
        {
            fail(lease, "account_deactivated");
            return;
        }
        if self.active.as_deref() != Some(&lease.key) {
            fail(lease, "desktop_account_changed");
            return;
        }
        if lease.state == LeaseState::Ready {
            return;
        }
        if !lease.requires_quota {
            lease.state = LeaseState::Ready;
            return;
        }
        let now = model::now();
        let usage = self
            .accounts
            .iter()
            .find(|a| a.key() == lease.key)
            .and_then(Account::current_usage);
        if mcp::fresh_active_usage(usage, now) {
            if usage
                .and_then(|u| u.available(now))
                .is_some_and(|(five, week)| lease.accepts_quota(five, week))
            {
                lease.state = LeaseState::Ready;
            } else {
                fail(lease, "quota_below_threshold");
            }
        }
    }
}

fn missing_lease() -> Value {
    mcp::failure(
        "lease_not_found",
        "No current reservation matches that lease_id.",
    )
}

fn fail(lease: &mut Lease, code: &'static str) {
    lease.state = LeaseState::Failed;
    lease.error = Some(code);
}
