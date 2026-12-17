use editor::Editor;
use gpui::{AppContext as _, DismissEvent, Entity, EventEmitter, Focusable, ReadGlobal, Styled};
use ui::{
    ActiveTheme, App, Color, Context, FluentBuilder, InteractiveElement, IntoElement, Label,
    LabelCommon, LabelSize, ParentElement, Render, SharedString, StyledExt, Window, div, h_flex,
    v_flex,
};
use workspace::ModalView;

pub struct ProfileModal {
    editor: Entity<Editor>,
    last_error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for ProfileModal {}
impl ModalView for ProfileModal {}

impl Focusable for ProfileModal {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl ProfileModal {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("work", window, cx);
            editor
        });

        Self {
            editor,
            last_error: None,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let profile = self.editor.update(cx, |editor, cx| {
            let text = editor.text(cx).trim().to_string();
            editor.clear(window, cx);
            text
        });

        if profile.is_empty() {
            cx.emit(DismissEvent);
            return;
        }

        if !paths::is_valid_profile_name(&profile) {
            self.last_error = Some(
                "Use letters, digits, '-', '_' or '.' for the profile name.".into(),
            );
            cx.notify();
            return;
        }

        match std::env::current_exe().and_then(|executable| {
            std::process::Command::new(executable)
                .arg("--profile")
                .arg(&profile)
                .spawn()
        }) {
            Ok(_) => cx.emit(DismissEvent),
            Err(error) => {
                self.last_error = Some(format!("Could not open profile: {error}").into());
                cx.notify();
            }
        }
    }
}

impl Render for ProfileModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        v_flex()
            .key_context("ProfileModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_3(cx)
            .w_96()
            .overflow_hidden()
            .child(
                div()
                    .p_2()
                    .border_b_1()
                    .border_color(theme.colors().border_variant)
                    .child(self.editor.clone()),
            )
            .child(
                h_flex()
                    .bg(theme.colors().editor_background)
                    .rounded_b_sm()
                    .w_full()
                    .p_2()
                    .gap_1()
                    .when_some(self.last_error.clone(), |this, error| {
                        this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                    })
                    .when(self.last_error.is_none(), |this| {
                        this.child(
                            Label::new(
                                "Open a window in a profile with its own settings, keys, and threads.",
                            )
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                        )
                    }),
            )
    }
}
