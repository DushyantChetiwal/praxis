use std::path::PathBuf;

use editor::Editor;
use gpui::{
    AppContext as _, DismissEvent, Entity, EventEmitter, Focusable,
    StatefulInteractiveElement as _, Styled, px,
};
use ui::{
    ActiveTheme, App, Button, ButtonCommon as _, ButtonStyle, Clickable as _, Color, Context,
    FluentBuilder, InteractiveElement, IntoElement, Label, LabelCommon, LabelSize, ParentElement,
    Render, SharedString, StyledExt, Window, div, h_flex, v_flex,
};
use workspace::ModalView;

pub struct ProfileModal {
    editor: Entity<Editor>,
    last_error: Option<SharedString>,
    registry: paths::ProfilesRegistry,
    current_folder: Option<PathBuf>,
    current_remote_connection: Option<remote::RemoteConnectionOptions>,
}

impl EventEmitter<DismissEvent> for ProfileModal {}
impl ModalView for ProfileModal {}

impl Focusable for ProfileModal {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl ProfileModal {
    pub fn new(
        current_folder: Option<PathBuf>,
        current_remote_connection: Option<remote::RemoteConnectionOptions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("work", window, cx);
            editor
        });
        Self {
            editor,
            last_error: None,
            registry: paths::ProfilesRegistry::load(),
            current_folder,
            current_remote_connection,
        }
    }

    fn save_registry(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = self.registry.save() {
            self.last_error = Some(format!("Could not save profiles: {error}").into());
        } else {
            self.last_error = None;
        }
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.editor.update(cx, |editor, cx| {
            let text = editor.text(cx).trim().to_string();
            editor.clear(window, cx);
            text
        });
        if name.is_empty() {
            return;
        }
        if !paths::is_valid_profile_name(&name) {
            self.last_error =
                Some("Use letters, digits, '-', '_' or '.' for the profile name.".into());
            cx.notify();
            return;
        }
        self.registry.ensure_profile(&name);
        self.save_registry(cx);
    }

    fn open_profile(&mut self, profile: &str, window: &mut Window, cx: &mut Context<Self>) {
        match workspace::open_profile_process(
            profile,
            self.current_folder.as_deref(),
            self.current_remote_connection.as_ref(),
        ) {
            Ok(()) => window.remove_window(),
            Err(error) => {
                self.last_error = Some(format!("Could not open profile: {error}").into());
                cx.notify();
            }
        }
    }

    fn assign_current_folder(&mut self, profile: &str, cx: &mut Context<Self>) {
        let Some(folder) = self.current_folder.clone() else {
            self.last_error = Some("Open a local folder to assign it to a profile.".into());
            cx.notify();
            return;
        };
        self.registry.assign_folder(&folder, Some(profile));
        self.save_registry(cx);
    }

    fn unassign_folder(&mut self, key: &str, cx: &mut Context<Self>) {
        self.registry.folders.remove(key);
        self.save_registry(cx);
    }

    fn delete_profile(&mut self, profile: &str, cx: &mut Context<Self>) {
        self.registry.remove_profile(profile);
        self.save_registry(cx);
    }

    fn set_default_profile(&mut self, profile: &str, cx: &mut Context<Self>) {
        self.registry.set_default_profile(profile);
        self.save_registry(cx);
    }
}

impl Render for ProfileModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current_profile = paths::profile()
            .unwrap_or(paths::DEFAULT_PROFILE)
            .to_owned();
        let profiles = self.registry.all_profiles();
        let default_profile = self.registry.default_profile_name();
        let current_folder = self.current_folder.clone();
        let assigned_profile = current_folder
            .as_deref()
            .and_then(|folder| self.registry.profile_for_folder(folder))
            .map(str::to_owned)
            .unwrap_or_else(|| default_profile.clone());

        v_flex()
            .key_context("ProfileModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_3(cx)
            .w(px(560.))
            .max_h(px(560.))
            .overflow_hidden()
            .child(
                div()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.colors().border_variant)
                    .child(Label::new("Profiles").size(LabelSize::Large)),
            )
            .child(
                v_flex()
                    .id("profile-modal-body")
                    .overflow_y_scroll()
                    .p_3()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                Label::new("This folder")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(
                                    current_folder
                                        .as_ref()
                                        .map(|folder| folder.display().to_string())
                                        .unwrap_or_else(|| "No local folder open".to_string()),
                                )
                                .size(LabelSize::Small),
                            )
                            .when(current_folder.is_some(), |this| {
                                this.child(h_flex().gap_1().flex_wrap().children(
                                    profiles.iter().map(|profile| {
                                        let profile_for_click = profile.clone();
                                        let selected = *profile == assigned_profile;
                                        Button::new(
                                            format!("assign-folder-{profile}"),
                                            profile.clone(),
                                        )
                                        .style(if selected {
                                            ButtonStyle::Filled
                                        } else {
                                            ButtonStyle::Outlined
                                        })
                                        .label_size(LabelSize::Small)
                                        .on_click(
                                            cx.listener(move |this, _, _window, cx| {
                                                this.assign_current_folder(&profile_for_click, cx);
                                            }),
                                        )
                                    }),
                                ))
                            }),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                Label::new("Profiles")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .children(profiles.iter().map(|profile| {
                                let profile_for_open = profile.clone();
                                let profile_for_delete = profile.clone();
                                let profile_for_default = profile.clone();
                                let is_current = *profile == current_profile;
                                let is_default = profile == paths::DEFAULT_PROFILE;
                                let is_default_profile = *profile == default_profile;
                                h_flex()
                                    .gap_2()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(Label::new(profile.clone()))
                                            .when(is_current, |this| {
                                                this.child(
                                                    Label::new("current")
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted),
                                                )
                                            })
                                            .when(is_default_profile, |this| {
                                                this.child(
                                                    Label::new("default")
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .when(!is_default_profile, |this| {
                                                this.child(
                                                    Button::new(
                                                        format!("default-profile-{profile}"),
                                                        "Set default",
                                                    )
                                                    .style(ButtonStyle::Outlined)
                                                    .label_size(LabelSize::Small)
                                                    .on_click(cx.listener(
                                                        move |this, _, _window, cx| {
                                                            this.set_default_profile(
                                                                &profile_for_default,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            })
                                            .child(
                                                Button::new(
                                                    format!("open-profile-{profile}"),
                                                    "Open",
                                                )
                                                .style(ButtonStyle::Outlined)
                                                .label_size(LabelSize::Small)
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.open_profile(
                                                            &profile_for_open,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .when(!is_default, |this| {
                                                this.child(
                                                    Button::new(
                                                        format!("delete-profile-{profile}"),
                                                        "Delete",
                                                    )
                                                    .style(ButtonStyle::Outlined)
                                                    .label_size(LabelSize::Small)
                                                    .on_click(cx.listener(
                                                        move |this, _, _window, cx| {
                                                            this.delete_profile(
                                                                &profile_for_delete,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                            }),
                                    )
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(self.editor.clone()))
                            .child(
                                Button::new("create-profile", "Create")
                                    .style(ButtonStyle::Filled)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm(&menu::Confirm, window, cx);
                                    })),
                            ),
                    )
                    .when(!self.registry.folders.is_empty(), |this| {
                        this.child(
                            v_flex()
                                .gap_1()
                                .child(
                                    Label::new("Folder assignments")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .children(self.registry.folders.iter().map(|(folder, profile)| {
                                    let key = folder.clone();
                                    h_flex()
                                        .gap_2()
                                        .justify_between()
                                        .child(
                                            v_flex()
                                                .child(
                                                    Label::new(folder.clone())
                                                        .size(LabelSize::Small),
                                                )
                                                .child(
                                                    Label::new(profile.clone())
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted),
                                                ),
                                        )
                                        .child(
                                            Button::new(format!("unassign-{folder}"), "Remove")
                                                .style(ButtonStyle::Outlined)
                                                .label_size(LabelSize::Small)
                                                .on_click(cx.listener(
                                                    move |this, _, _window, cx| {
                                                        this.unassign_folder(&key, cx);
                                                    },
                                                )),
                                        )
                                })),
                        )
                    })
                    .when_some(self.last_error.clone(), |this, error| {
                        this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                    }),
            )
    }
}
