use super::*;

pub(super) enum UpdateState {
    Unchecked,
    Current,
    Checking,
    Available(update::Release),
    Downloading,
    Restarting,
    Failed(String),
}

impl UpdateState {
    pub(super) fn installing(&self) -> bool {
        matches!(self, Self::Downloading | Self::Restarting)
    }
}

impl App {
    pub(super) fn toggle_diagnostics(&mut self) {
        let enabled = self.checked("diagnostics");
        if enabled == self.prefs.diagnostics {
            return;
        }
        let prefs = Preferences {
            diagnostics: enabled,
            ..self.prefs
        };
        let result = (|| {
            if enabled {
                crate::diagnostics::enable(&self.dir)?;
            }
            store::save_preferences(&self.dir, prefs)
        })();
        if let Err(error) = result {
            if enabled {
                crate::diagnostics::disable();
            }
            self.set_checked("diagnostics", self.prefs.diagnostics);
            self.label("settingsStatus", &error.to_string());
            return;
        }
        self.prefs = prefs;
        if !enabled {
            crate::diagnostics::disable();
        }
        self.label(
            "settingsStatus",
            if enabled {
                tr(
                    "Logging on. Repeat the failed action and save the log.",
                    "Логирование включено. Повторите действие с ошибкой и сохраните лог.",
                )
            } else {
                tr(
                    "Logging off. You can still save or clear the log.",
                    "Логирование выключено. Лог можно сохранить или очистить.",
                )
            },
        );
    }

    pub(super) fn export_diagnostics(&self) {
        let Some(path) = self.file_dialog(true, false, true) else {
            return;
        };
        match crate::diagnostics::export(&self.dir, &path) {
            Ok(()) => self.label("settingsStatus", tr("Log saved.", "Лог сохранён.")),
            Err(error) => self.label("settingsStatus", &error.to_string()),
        }
    }

    pub(super) fn clear_diagnostics(&self) {
        match crate::diagnostics::clear(&self.dir) {
            Ok(()) => self.label("settingsStatus", tr("Log cleared.", "Лог очищен.")),
            Err(error) => self.label("settingsStatus", &error.to_string()),
        }
    }

    pub(super) fn reset_threshold_switch(&mut self) {
        if matches!(
            self.queued,
            Some(Request::Switch {
                source: SwitchSource::Automatic,
                ..
            })
        ) {
            self.queued = None;
        }
        self.auto_switch.tried.clear();
        self.auto_switch.cancelled = false;
    }

    pub(super) fn save_auto_threshold(&mut self) {
        let widget = self.widget("autoThreshold");
        let previous = self.prefs.auto_switch_percent.clamp(1, 100);
        let percent = unsafe { Rspin_box_get_value(widget) }
            .round()
            .clamp(1., 100.) as u8;
        if percent == previous {
            return;
        }
        let prefs = Preferences {
            auto_switch_percent: percent,
            ..self.prefs
        };
        match store::save_preferences(&self.dir, prefs) {
            Ok(()) => {
                self.prefs = prefs;
                self.reset_threshold_switch();
                self.label("settingsStatus", "");
            }
            Err(error) => {
                unsafe { Rspin_box_set_value(widget, f64::from(previous)) };
                self.label("settingsStatus", &error.to_string());
            }
        }
    }

    pub(super) fn refresh_language_choices(&self) {
        let picker = self.widget("languagePicker");
        unsafe {
            Rcombo_box_clear_items(picker);
            for label in [tr("System", "Системный"), "English", "Русский"] {
                Rcombo_box_add_item(picker, c(label).as_ptr());
            }
            Rcombo_box_set_selected(
                picker,
                match self.prefs.language {
                    Language::System => 0,
                    Language::English => 1,
                    Language::Russian => 2,
                },
            );
        }
    }

    pub(super) fn choose_language(&mut self) {
        let language = match unsafe { Rcombo_box_get_selected(self.widget("languagePicker")) } {
            0 => Language::System,
            1 => Language::English,
            2 => Language::Russian,
            _ => return,
        };
        if language == self.prefs.language {
            return;
        }
        let mut prefs = self.prefs;
        prefs.language = language;
        if let Err(error) = store::save_preferences(&self.dir, prefs) {
            self.refresh_language_choices();
            self.label("settingsStatus", &error.to_string());
            return;
        }
        self.prefs = prefs;
        i18n::set(language);
        self.refresh_language_choices();
        self.label("settingsStatus", "");
        for (index, header) in account_headers().iter().enumerate() {
            unsafe { Rtable_set_column_header(self.table, index as i32, c(header).as_ptr()) };
        }
        self.refresh_tray_menu();
        if self.job.is_none() && self.queued.is_none() {
            self.status(tr("Select an account.", "Выберите аккаунт."));
        }
        self.render_update();
    }

    pub(super) fn render_update(&self) {
        let mut info = format!("{} {}", tr("Version", "Версия"), update::VERSION);
        let (button, detail, enabled) = match &self.update {
            UpdateState::Unchecked => (
                tr("Check for updates", "Проверить обновления"),
                String::new(),
                true,
            ),
            UpdateState::Current => (
                tr("Check for updates", "Проверить обновления"),
                tr("Up to date", "Установлена последняя версия").into(),
                true,
            ),
            UpdateState::Checking => (tr("Checking…", "Проверяю…"), String::new(), false),
            UpdateState::Available(release) => (
                tr("Update", "Обновить"),
                format!("{} {}", tr("Available", "Доступна"), release.tag),
                true,
            ),
            UpdateState::Downloading => (tr("Downloading…", "Скачиваю…"), String::new(), false),
            UpdateState::Restarting => (tr("Restarting…", "Перезапускаю…"), String::new(), false),
            UpdateState::Failed(error) => {
                (tr("Check again", "Проверить снова"), error.clone(), true)
            }
        };
        if !detail.is_empty() {
            info.push_str(" · ");
            info.push_str(&detail);
        }
        self.label("updateStatus", &info);
        unsafe { Rbutton_set_text(self.widget("updateButton"), c(button).as_ptr()) };
        self.enabled("updateButton", enabled);
    }

    pub(super) fn update_action(&mut self) {
        let tx = self.tx.clone();
        match &self.update {
            UpdateState::Available(release) => {
                if self.switch_in_progress() {
                    self.update_busy_message();
                    return;
                }
                let release = release.clone();
                self.update = UpdateState::Downloading;
                thread::spawn(move || {
                    let staged = update::prepare(&release);
                    post(&tx, Event::UpdateReady(release, staged));
                });
            }
            UpdateState::Unchecked | UpdateState::Current | UpdateState::Failed(_) => {
                self.update = UpdateState::Checking;
                thread::spawn(move || post(&tx, Event::UpdateChecked(update::check())));
            }
            _ => return,
        }
        self.render_update();
    }

    pub(super) fn update_checked(&mut self, checked: io::Result<Option<update::Release>>) {
        self.update = match checked {
            Ok(Some(release)) => UpdateState::Available(release),
            Ok(None) => UpdateState::Current,
            Err(error) => UpdateState::Failed(error.to_string()),
        };
        self.render_update();
    }

    pub(super) fn update_ready(
        &mut self,
        release: update::Release,
        staged: io::Result<update::Staged>,
    ) {
        self.update = UpdateState::Available(release);
        self.render_update();
        match staged {
            Ok(_) if self.switch_in_progress() => self.update_busy_message(),
            Ok(staged) => match staged.restart() {
                Ok(()) => {
                    self.update = UpdateState::Restarting;
                    self.render_update();
                    unsafe { Rquit(0) };
                }
                Err(error) => self.label("updateStatus", &error.to_string()),
            },
            Err(error) => self.label("updateStatus", &error.to_string()),
        }
    }

    fn update_busy_message(&self) {
        self.label(
            "updateStatus",
            tr(
                "Wait for the account switch to finish.",
                "Дождитесь завершения смены аккаунта.",
            ),
        );
    }

    fn switch_in_progress(&self) -> bool {
        self.job.as_ref().is_some_and(|job| job.kind == Job::Switch)
    }
}
