use gpui::{IntoElement, Window, prelude::*};

use crate::{ButtonLike, prelude::*};

/// A button that takes an underline to look like a regular web link.
/// It also contains an arrow icon to communicate the link takes you out of Zed.
///
/// # Usage Example
///
/// ```
/// use ui::ButtonLink;
///
/// let button_link = ButtonLink::new("Click me", "https://example.com");
/// ```
#[derive(IntoElement, RegisterComponent)]
pub struct ButtonLink {
    label: SharedString,
    label_size: LabelSize,
    label_color: Color,
    line_clamp: Option<usize>,
    underline_on_hover: bool,
    link: String,
    no_icon: bool,
}

impl ButtonLink {
    pub fn new(label: impl Into<SharedString>, link: impl Into<String>) -> Self {
        Self {
            link: link.into(),
            label: label.into(),
            label_size: LabelSize::Default,
            label_color: Color::Default,
            line_clamp: None,
            underline_on_hover: false,
            no_icon: false,
        }
    }

    pub fn no_icon(mut self, no_icon: bool) -> Self {
        self.no_icon = no_icon;
        self
    }

    pub fn label_size(mut self, label_size: LabelSize) -> Self {
        self.label_size = label_size;
        self
    }

    pub fn label_color(mut self, label_color: Color) -> Self {
        self.label_color = label_color;
        self
    }

    /// Let the link grow with its label up to the given number of lines.
    pub fn line_clamp(mut self, lines: usize) -> Self {
        self.line_clamp = Some(lines);
        self
    }

    pub fn underline_on_hover(mut self) -> Self {
        self.underline_on_hover = true;
        self
    }
}

impl RenderOnce for ButtonLink {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = format!("{}-{}", self.label, self.link);

        ButtonLike::new(id)
            .size(ButtonSize::None)
            .when(self.underline_on_hover, |this| {
                this.style(ButtonStyle::Transparent)
            })
            .when(self.line_clamp.is_some(), |this| this.auto_height())
            .child(
                h_flex()
                    .id("link-content")
                    .when(self.underline_on_hover, |this| {
                        this.hover(|mut style| {
                            style.text_style().underline = Some(gpui::UnderlineStyle {
                                thickness: px(1.),
                                color: Some(cx.theme().colors().text_muted.opacity(0.4)),
                                wavy: false,
                            });
                            style
                        })
                    })
                    .when(self.line_clamp.is_some(), |this| {
                        this.min_w_0().max_w_full()
                    })
                    .gap_0p5()
                    .child(
                        Label::new(self.label)
                            .size(self.label_size)
                            .color(self.label_color)
                            .when_some(self.line_clamp, |label, lines| label.line_clamp(lines))
                            .when(!self.underline_on_hover, |label| label.underline()),
                    )
                    .when(!self.no_icon, |this| {
                        this.child(
                            Icon::new(IconName::ArrowUpRight)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            )
            .on_click(move |_, _, cx| cx.open_url(&self.link))
            .into_any_element()
    }
}

impl Component for ButtonLink {
    fn scope() -> ComponentScope {
        ComponentScope::Navigation
    }

    fn description() -> &'static str {
        "A button that opens a URL."
    }

    fn preview(_window: &mut Window, _cx: &mut App) -> AnyElement {
        v_flex()
            .gap_6()
            .child(example_group(vec![single_example(
                "Simple",
                ButtonLink::new("zed.dev", "https://zed.dev").into_any_element(),
            )]))
            .into_any_element()
    }
}
