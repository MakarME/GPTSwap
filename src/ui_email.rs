use super::{App, Event, Job, c, post, tr, window_handle};
use raven::*;
use std::{ffi::c_void, sync::mpsc};
use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
    UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, GetWindowRect, SetWindowLongW, WS_EX_APPWINDOW,
        WS_EX_TOOLWINDOW,
    },
};

const CARD: &str = r##"
<Window Title="GPTSwap" Width="384" Height="172" Hidden="true" Borderless="true" Resizable="false">
  <Border Background="#111B16" BorderColor="#365A47" BorderWidth="1" CornerRadius="12" Padding="16,13">
    <VBox Spacing="7">
      <HBox Spacing="8">
        <Border Background="#50D994" CornerRadius="3" Width="6" Height="17" Slot.VAlign="Center"/>
        <Label Text="GPTSwap" TextColor="#79DCAA" FontSize="13" Slot.Fill="1" Slot.VAlign="Center"/>
        <Button Name="dismiss" Text="×" Style="Flat" Width="26" Height="24" OnClicked="email-no"/>
      </HBox>
      <Label Name="question" FontSize="17" TextColor="#F1F7F3"/>
      <Label Name="address" TextColor="#B5CAC0" FontSize="13"/>
      <Label Slot.Fill="1"/>
      <HBox Spacing="8">
        <Label Slot.Fill="1"/>
        <Button Name="no" Width="76" OnClicked="email-no"/>
        <Button Name="yes" Width="158" Style="Primary" OnClicked="email-yes"/>
      </HBox>
    </VBox>
  </Border>
</Window>
"##;

pub(super) struct Prompt {
    window: Rid,
    reply: mpsc::Sender<bool>,
}

impl Drop for Prompt {
    fn drop(&mut self) {
        unsafe { Rwindow_destroy(self.window) };
    }
}

pub(super) fn bind(tx: &mpsc::Sender<Event>) {
    for (name, accepted) in [("email-yes", true), ("email-no", false)] {
        let tx = tx.clone();
        action_bind(name, move |sender, _| {
            post(&tx, Event::EmailAnswer(sender, accepted))
        });
    }
}

unsafe extern "C" fn close(window: Rid, data: *mut c_void) -> i32 {
    let tx = unsafe { &*data.cast::<mpsc::Sender<Event>>() };
    post(tx, Event::EmailAnswer(window, false));
    0
}

fn place(window: Rid, root: Rid) {
    let hwnd = window_handle(window);
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mut bounds = RECT::default();
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongW(
            hwnd,
            GWL_EXSTYLE,
            ((style & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW) as i32,
        );
        let display = MonitorFromWindow(window_handle(root), MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(display, &mut monitor) != 0 && GetWindowRect(hwnd, &mut bounds) != 0 {
            let work = monitor.rcWork;
            let margin = (18.0 * Rwindow_get_scale(window)).round() as i32;
            let x = (work.right - (bounds.right - bounds.left) - margin).max(work.left);
            let y = (work.bottom - (bounds.bottom - bounds.top) - margin).max(work.top);
            Rwindow_set_position(window, x, y);
        }
        Rwindow_set_topmost(window, 1);
    }
}

impl App {
    pub(super) fn prompt_email_access(&mut self, email: &str, reply: mpsc::Sender<bool>) {
        if self.email_prompt.is_some()
            || !self
                .job
                .as_ref()
                .is_some_and(|job| job.kind == Job::Switch && job.cancel.can_cancel())
        {
            return;
        }
        let window = window_from_xml(CARD);
        if window == 0 {
            crate::diagnostics::record(format_args!("email prompt creation failed"));
            return;
        }
        let question = tr("Can you access this inbox?", "Есть доступ к этой почте?");
        let address = if email.chars().count() > 42 {
            format!(
                "{}…{}",
                email.chars().take(21).collect::<String>(),
                email
                    .chars()
                    .skip(email.chars().count() - 17)
                    .collect::<String>()
            )
        } else {
            email.to_owned()
        };
        unsafe {
            Rlabel_set_text(widget_find(window, "question"), c(question).as_ptr());
            Rlabel_set_text(widget_find(window, "address"), c(&address).as_ptr());
            Rbutton_set_text(widget_find(window, "no"), c(tr("No", "Нет")).as_ptr());
            Rbutton_set_text(
                widget_find(window, "yes"),
                c(tr("Yes, enter code", "Да, ввести код")).as_ptr(),
            );
            Rwindow_set_close_callback(
                window,
                Some(close),
                std::ptr::from_mut(&mut *self.callback_tx).cast(),
            );
            Rwindow_register_shortcut(window, R_KEY_ESCAPE, 0, c("email-no").as_ptr());
        }
        place(window, self.root);
        self.email_prompt = Some(Prompt { window, reply });
        self.status(tr(
            "Waiting for email confirmation…",
            "Жду подтверждения доступа к почте…",
        ));
        unsafe { Rwindow_show(window) };
    }

    pub(super) fn answer_email_prompt(&mut self, sender: Rid, accepted: bool) {
        let Some(prompt) = self.email_prompt.take() else {
            return;
        };
        if sender == prompt.window
            || ["yes", "no", "dismiss"]
                .iter()
                .any(|name| widget_find(prompt.window, name) == sender)
        {
            let _ = prompt.reply.send(accepted);
        } else {
            self.email_prompt = Some(prompt);
        }
    }

    pub(super) fn dismiss_email_prompt(&mut self) {
        self.email_prompt.take();
    }
}
