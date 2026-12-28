use super::{App, c, local_format, native, tr, window_handle};
use crate::{crypto, model};
use raven::*;
use std::ptr::null_mut;

#[derive(Clone, Copy)]
pub(super) enum Field {
    Email,
    Password,
    Code,
    Key,
}

const ITEMS: [(&str, [&str; 2]); 4] = [
    ("copy-email", ["Email", "Почта"]),
    ("copy-password", ["Password", "Пароль"]),
    ("copy-totp", ["Current 2FA code", "Текущий код 2FA"]),
    ("copy-totp-key", ["2FA key", "Ключ 2FA"]),
];

pub(super) struct Menu {
    widget: Rid,
    items: [Rid; ITEMS.len()],
    account: Option<String>,
}

impl Menu {
    fn new() -> Self {
        let widget = unsafe { Rwidget_create(R_WIDGET_MENU) };
        let items = ITEMS.map(|(action, _)| unsafe {
            let item = Rmenu_add_item(widget, c" ".as_ptr());
            Rwidget_set_action(item, c(action).as_ptr());
            item
        });
        Self {
            widget,
            items,
            account: None,
        }
    }
}

impl App {
    pub(super) fn open_copy_menu(&mut self) {
        let Some(key) = self.selected_key() else {
            return;
        };
        let Some(account) = self.accounts.iter().find(|a| a.key() == key) else {
            return;
        };
        let available = [
            true,
            !account.password.is_empty(),
            !account.secret.is_empty(),
            !account.secret.is_empty(),
        ];
        let mut x = 0.0;
        let mut y = 0.0;
        let mut h = 0.0;
        unsafe {
            Rwidget_get_rect(self.widget("copyLogin"), &mut x, &mut y, null_mut(), &mut h);
        }
        let menu = self.copy_menu.get_or_insert_with(Menu::new);
        menu.account = Some(key);
        for ((item, (_, [en, ru])), enabled) in menu.items.into_iter().zip(ITEMS).zip(available) {
            unsafe {
                Rmenu_item_set_text(item, c(tr(en, ru)).as_ptr());
                Rwidget_set_enabled(item, enabled.into());
            }
        }
        unsafe { Rmenu_open(menu.widget, self.root, x, y + h + 3.0) };
    }

    pub(super) fn copy_login_field(&mut self, field: Field) {
        let Some(key) = self.copy_menu.as_mut().and_then(|menu| menu.account.take()) else {
            return;
        };
        let Some(account) = self.accounts.iter().find(|a| a.key() == key) else {
            return;
        };
        let code;
        let now = model::now();
        let (value, status) = match field {
            Field::Email => (
                &account.email,
                tr("Email copied.", "Почта скопирована.").into(),
            ),
            Field::Password => (
                &account.password,
                tr("Password copied.", "Пароль скопирован.").into(),
            ),
            Field::Key => (
                &account.secret,
                tr("2FA key copied.", "Ключ 2FA скопирован.").into(),
            ),
            Field::Code => {
                code = match crypto::totp(&account.secret, now) {
                    Ok(code) => code,
                    Err(error) => {
                        self.status(&error.to_string());
                        return;
                    }
                };
                let seconds = 30 - now % 30;
                (
                    &code,
                    local_format!(
                        "2FA code copied · {seconds} s left",
                        "Код 2FA скопирован · осталось {seconds} сек."
                    ),
                )
            }
        };
        if value.is_empty() {
            return;
        }
        let message = if native::copy_login_field(window_handle(self.root), value).is_ok() {
            &status
        } else {
            tr(
                "Could not copy. Try again.",
                "Не удалось скопировать. Попробуйте ещё раз.",
            )
        };
        self.status(message);
    }
}
