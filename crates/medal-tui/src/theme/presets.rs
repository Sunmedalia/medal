//! 内置配色预设调色板构造与自定义语义色覆写。

use ratatui::style::{Color, Modifier, Style};

use super::{ThemeConfig, ThemePalette, ThemePreset, parse_color_spec};

impl ThemePalette {
    pub(super) fn apply_overrides(&mut self, cfg: &ThemeConfig) {
        if let Some(c) = cfg.brand.as_deref().and_then(parse_color_spec) {
            self.brand = Style::default().fg(c).add_modifier(Modifier::BOLD);
        }
        if let Some(c) = cfg.accent.as_deref().and_then(parse_color_spec) {
            let bold_c = Style::default().fg(c).add_modifier(Modifier::BOLD);
            self.accent = bold_c;
            self.user_bar = bold_c;
            self.border_focus = Style::default().fg(c);
            self.key_hint = bold_c;
            self.input_focus = bold_c;
            self.selection_marker = bold_c;
        }
        if let Some(c) = cfg.success.as_deref().and_then(parse_color_spec) {
            self.success = Style::default().fg(c);
            self.tool_ok = Style::default().fg(c);
            self.ctx_ok = Style::default().fg(c);
            self.badge_ok = Style::default().fg(c).add_modifier(Modifier::BOLD);
        }
        if let Some(c) = cfg.warn.as_deref().and_then(parse_color_spec) {
            self.warn = Style::default().fg(c);
            self.ctx_warn = Style::default().fg(c);
            self.badge_warn = Style::default().fg(c).add_modifier(Modifier::BOLD);
        }
        if let Some(c) = cfg.error.as_deref().and_then(parse_color_spec) {
            let bold_c = Style::default().fg(c).add_modifier(Modifier::BOLD);
            self.error = bold_c;
            self.tool_err = Style::default().fg(c);
            self.ctx_danger = bold_c;
            self.badge_err = bold_c;
        }
        if let Some(c) = cfg.dim.as_deref().and_then(parse_color_spec) {
            let dim = Style::default().fg(c);
            self.dim = dim;
            self.tool_meta = dim;
            self.border = dim;
            self.divider = dim;
            self.rule = dim;
            self.pill_muted = dim;
            self.gauge_track = dim;
            self.code_gutter = dim;
            self.code_fence = dim;
        }
    }

    pub(super) fn monochrome(preset: ThemePreset) -> Self {
        let dim = Style::default().add_modifier(Modifier::DIM);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let italic = Style::default().add_modifier(Modifier::ITALIC);
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        let underline = Style::default().add_modifier(Modifier::UNDERLINED);
        Self {
            use_color: false,
            preset,
            is_light: false,
            truecolor: false,
            brand: bold,
            accent: bold,
            normal: Style::default(),
            dim,
            bold,
            info: bold,
            success: bold,
            warn: bold,
            error: bold.patch(underline),
            user_bar: bold,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: bold.patch(underline),
            heading_2: bold,
            heading_3: bold,
            code_inline: italic,
            code_fence: dim,
            code_lang: bold,
            code_keyword: bold,
            code_string: italic,
            code_comment: dim,
            code_number: Style::default(),
            code_type: bold,
            code_gutter: dim,
            code_fn: Style::default(),
            code_attr: dim,
            quote: dim.add_modifier(Modifier::ITALIC),
            callout_note: bold,
            callout_tip: bold,
            callout_important: bold,
            callout_warn: bold,
            callout_caution: bold.patch(underline),
            table_border: dim,
            table_header: bold,
            link_url: dim,
            list_bullet: bold,
            diff_add: bold,
            diff_add_inline: bold.patch(reversed),
            diff_del: dim,
            diff_del_inline: dim.patch(reversed),
            diff_hunk: bold,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: bold,
            tool_ok: bold,
            tool_err: bold.patch(underline),
            tool_meta: dim,
            border: dim,
            composer_border: dim,
            border_focus: bold,
            shell_accent: bold,
            selection: reversed,
            match_highlight: bold.patch(underline),
            ctx_ok: Style::default(),
            ctx_warn: bold,
            ctx_danger: bold.patch(reversed),
            key_hint: bold,
            divider: dim,
            rule: dim,
            selection_marker: bold,
            pill_muted: dim,
            badge_ok: bold,
            badge_warn: bold.patch(underline),
            badge_err: bold.patch(reversed),
            input_focus: bold.patch(underline),
            card_title: bold,
            gauge_track: dim,
            token_in: Style::default(),
            token_out: bold,
            token_cache: dim,
            effort_off: dim,
            effort_low: Style::default(),
            effort_medium: Style::default().add_modifier(Modifier::ITALIC),
            effort_high: bold,
            effort_xhigh: bold.patch(underline),
            effort_max: bold.patch(reversed),
        }
    }

    pub(super) fn dark() -> Self {
        let fg = |color: Color| Style::default().fg(color);
        let fg_bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        let dim = fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let cyan_bold = fg_bold(Color::Cyan);
        Self {
            use_color: true,
            preset: ThemePreset::Dark,
            is_light: false,
            truecolor: false,
            brand: cyan_bold,
            accent: cyan_bold,
            normal: Style::default(),
            dim,
            bold,
            info: fg(Color::Cyan),
            success: fg(Color::Green),
            warn: fg(Color::Yellow),
            error: fg_bold(Color::Red),
            user_bar: cyan_bold,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: cyan_bold.add_modifier(Modifier::UNDERLINED),
            heading_2: fg_bold(Color::Blue),
            heading_3: fg_bold(Color::Magenta),
            code_inline: fg(Color::Cyan),
            code_fence: dim,
            code_lang: fg_bold(Color::Yellow),
            code_keyword: fg_bold(Color::Magenta),
            code_string: fg(Color::Green),
            code_comment: dim.add_modifier(Modifier::ITALIC),
            code_number: fg(Color::Yellow),
            code_type: fg(Color::Cyan),
            code_gutter: dim,
            code_fn: fg_bold(Color::Blue),
            code_attr: fg(Color::Yellow),
            quote: fg(Color::Gray).add_modifier(Modifier::ITALIC),
            callout_note: cyan_bold,
            callout_tip: fg_bold(Color::Green),
            callout_important: fg_bold(Color::Magenta),
            callout_warn: fg_bold(Color::Yellow),
            callout_caution: fg_bold(Color::Red),
            table_border: dim,
            table_header: cyan_bold,
            link_url: dim,
            list_bullet: fg(Color::Cyan),
            diff_add: fg(Color::Green),
            diff_add_inline: fg_bold(Color::Green).add_modifier(Modifier::UNDERLINED),
            diff_del: fg(Color::Red),
            diff_del_inline: fg_bold(Color::Red).add_modifier(Modifier::UNDERLINED),
            diff_hunk: cyan_bold,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: fg(Color::Cyan),
            tool_ok: fg(Color::Green),
            tool_err: fg(Color::Red),
            tool_meta: dim,
            border: dim,
            composer_border: fg(Color::Gray).add_modifier(Modifier::DIM),
            border_focus: fg(Color::Cyan),
            shell_accent: fg_bold(Color::Yellow),
            selection: bold.add_modifier(Modifier::REVERSED),
            match_highlight: fg_bold(Color::Yellow).add_modifier(Modifier::UNDERLINED),
            ctx_ok: fg(Color::Green),
            ctx_warn: fg(Color::Yellow),
            ctx_danger: fg_bold(Color::Red),
            key_hint: cyan_bold,
            divider: dim,
            rule: dim,
            selection_marker: cyan_bold,
            pill_muted: fg(Color::Gray),
            badge_ok: fg_bold(Color::Green),
            badge_warn: fg_bold(Color::Yellow),
            badge_err: fg_bold(Color::Red),
            input_focus: cyan_bold,
            card_title: fg_bold(Color::Blue),
            gauge_track: dim,
            token_in: fg(Color::Cyan),
            token_out: fg(Color::Green),
            token_cache: fg(Color::Yellow),
            effort_off: dim,
            effort_low: fg(Color::Green),
            effort_medium: fg(Color::Cyan),
            effort_high: fg_bold(Color::Yellow),
            effort_xhigh: fg_bold(Color::Magenta),
            effort_max: fg_bold(Color::Red),
        }
    }

    pub(super) fn light() -> Self {
        let fg = |color: Color| Style::default().fg(color);
        let fg_bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        let dim = fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let blue_bold = fg_bold(Color::Blue);
        Self {
            use_color: true,
            preset: ThemePreset::Light,
            is_light: true,
            truecolor: false,
            brand: blue_bold,
            accent: blue_bold,
            normal: Style::default(),
            dim,
            bold,
            info: fg(Color::Blue),
            success: fg(Color::Green),
            warn: fg(Color::Magenta),
            error: fg_bold(Color::Red),
            user_bar: blue_bold,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: blue_bold.add_modifier(Modifier::UNDERLINED),
            heading_2: fg_bold(Color::Cyan),
            heading_3: fg_bold(Color::Magenta),
            code_inline: fg(Color::Blue),
            code_fence: dim,
            code_lang: fg_bold(Color::Magenta),
            code_keyword: fg_bold(Color::Magenta),
            code_string: fg(Color::Green),
            code_comment: dim.add_modifier(Modifier::ITALIC),
            code_number: fg(Color::Blue),
            code_type: fg(Color::Cyan),
            code_gutter: dim,
            code_fn: fg_bold(Color::Blue),
            code_attr: fg(Color::Magenta),
            quote: dim.add_modifier(Modifier::ITALIC),
            callout_note: blue_bold,
            callout_tip: fg_bold(Color::Green),
            callout_important: fg_bold(Color::Magenta),
            callout_warn: fg_bold(Color::Red),
            callout_caution: fg_bold(Color::Red),
            table_border: dim,
            table_header: blue_bold,
            link_url: dim,
            list_bullet: fg(Color::Blue),
            diff_add: fg(Color::Green),
            diff_add_inline: fg_bold(Color::Green).add_modifier(Modifier::UNDERLINED),
            diff_del: fg(Color::Red),
            diff_del_inline: fg_bold(Color::Red).add_modifier(Modifier::UNDERLINED),
            diff_hunk: blue_bold,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: fg(Color::Blue),
            tool_ok: fg(Color::Green),
            tool_err: fg(Color::Red),
            tool_meta: dim,
            border: dim,
            composer_border: fg(Color::DarkGray),
            border_focus: fg(Color::Blue),
            shell_accent: fg_bold(Color::Magenta),
            selection: bold.add_modifier(Modifier::REVERSED),
            match_highlight: fg_bold(Color::Magenta).add_modifier(Modifier::UNDERLINED),
            ctx_ok: fg(Color::Green),
            ctx_warn: fg(Color::Magenta),
            ctx_danger: fg_bold(Color::Red),
            key_hint: blue_bold,
            divider: dim,
            rule: dim,
            selection_marker: blue_bold,
            pill_muted: dim,
            badge_ok: fg_bold(Color::Green),
            badge_warn: fg_bold(Color::Magenta),
            badge_err: fg_bold(Color::Red),
            input_focus: blue_bold,
            card_title: blue_bold,
            gauge_track: dim,
            token_in: fg(Color::Blue),
            token_out: fg(Color::Green),
            token_cache: fg(Color::Magenta),
            effort_off: dim,
            effort_low: fg(Color::Green),
            effort_medium: fg(Color::Cyan),
            effort_high: fg(Color::Blue),
            effort_xhigh: fg(Color::Magenta),
            effort_max: fg_bold(Color::Red),
        }
    }

    pub(super) fn high_contrast() -> Self {
        let fg_bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let bright_cyan = fg_bold(Color::LightCyan);
        let bright_white = Style::default().fg(Color::White);
        let gray = Style::default().fg(Color::Gray);
        Self {
            use_color: true,
            preset: ThemePreset::HighContrast,
            is_light: false,
            truecolor: false,
            brand: bright_cyan,
            accent: bright_cyan,
            normal: bright_white,
            dim: gray,
            bold: bold.fg(Color::White),
            info: bright_cyan,
            success: fg_bold(Color::LightGreen),
            warn: fg_bold(Color::LightYellow),
            error: fg_bold(Color::LightRed).add_modifier(Modifier::UNDERLINED),
            user_bar: bright_cyan,
            user_text: bold.fg(Color::White),
            thinking: gray.add_modifier(Modifier::ITALIC),
            heading_1: bright_cyan.add_modifier(Modifier::UNDERLINED),
            heading_2: fg_bold(Color::LightYellow),
            heading_3: fg_bold(Color::LightMagenta),
            code_inline: fg_bold(Color::LightCyan),
            code_fence: gray,
            code_lang: fg_bold(Color::LightYellow),
            code_keyword: fg_bold(Color::LightMagenta),
            code_string: fg_bold(Color::LightGreen),
            code_comment: gray.add_modifier(Modifier::ITALIC),
            code_number: fg_bold(Color::LightYellow),
            code_type: fg_bold(Color::LightCyan),
            code_gutter: gray,
            code_fn: fg_bold(Color::LightBlue),
            code_attr: fg_bold(Color::LightYellow),
            quote: bright_white.add_modifier(Modifier::ITALIC),
            callout_note: bright_cyan,
            callout_tip: fg_bold(Color::LightGreen),
            callout_important: fg_bold(Color::LightMagenta),
            callout_warn: fg_bold(Color::LightYellow),
            callout_caution: fg_bold(Color::LightRed),
            table_border: gray,
            table_header: bright_cyan,
            link_url: gray.add_modifier(Modifier::UNDERLINED),
            list_bullet: bright_cyan,
            diff_add: fg_bold(Color::LightGreen),
            diff_add_inline: fg_bold(Color::LightGreen).add_modifier(Modifier::REVERSED),
            diff_del: fg_bold(Color::LightRed),
            diff_del_inline: fg_bold(Color::LightRed).add_modifier(Modifier::REVERSED),
            diff_hunk: bright_cyan,
            diff_header: bold.fg(Color::White),
            diff_ctx: gray,
            tool_running: bright_cyan,
            tool_ok: fg_bold(Color::LightGreen),
            tool_err: fg_bold(Color::LightRed),
            tool_meta: gray,
            border: gray,
            composer_border: gray,
            border_focus: bright_cyan,
            shell_accent: fg_bold(Color::LightYellow),
            selection: bold.add_modifier(Modifier::REVERSED),
            match_highlight: fg_bold(Color::LightYellow).add_modifier(Modifier::REVERSED),
            ctx_ok: fg_bold(Color::LightGreen),
            ctx_warn: fg_bold(Color::LightYellow),
            ctx_danger: fg_bold(Color::LightRed).add_modifier(Modifier::REVERSED),
            key_hint: bright_cyan,
            divider: gray,
            rule: gray,
            selection_marker: bright_cyan,
            pill_muted: gray,
            badge_ok: fg_bold(Color::LightGreen),
            badge_warn: fg_bold(Color::LightYellow),
            badge_err: fg_bold(Color::LightRed),
            input_focus: bright_cyan.add_modifier(Modifier::UNDERLINED),
            card_title: fg_bold(Color::LightYellow),
            gauge_track: gray,
            token_in: fg_bold(Color::LightCyan),
            token_out: fg_bold(Color::LightGreen),
            token_cache: fg_bold(Color::LightYellow),
            effort_off: gray,
            effort_low: fg_bold(Color::LightGreen),
            effort_medium: fg_bold(Color::LightCyan),
            effort_high: fg_bold(Color::LightYellow),
            effort_xhigh: fg_bold(Color::LightMagenta),
            effort_max: fg_bold(Color::LightRed),
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn truecolor_dark() -> Self {
        let rgb = |r: u8, g: u8, b: u8| Style::default().fg(Color::Rgb(r, g, b));
        let rgb_bold = |r: u8, g: u8, b: u8| {
            Style::default()
                .fg(Color::Rgb(r, g, b))
                .add_modifier(Modifier::BOLD)
        };
        let dim = rgb(118, 128, 146);
        let rule = rgb(68, 76, 92);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let sky = rgb_bold(125, 207, 255);
        let green = rgb(158, 206, 106);
        let red = rgb(247, 118, 142);
        let amber = rgb(224, 175, 104);
        let purple = rgb(187, 154, 247);
        let blue = rgb(122, 162, 247);
        Self {
            use_color: true,
            preset: ThemePreset::Truecolor,
            is_light: false,
            truecolor: true,
            brand: sky,
            accent: sky,
            normal: Style::default(),
            dim,
            bold,
            info: rgb(125, 207, 255),
            success: green,
            warn: amber,
            error: red.add_modifier(Modifier::BOLD),
            user_bar: sky,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: sky.add_modifier(Modifier::UNDERLINED),
            heading_2: blue.add_modifier(Modifier::BOLD),
            heading_3: purple.add_modifier(Modifier::BOLD),
            code_inline: rgb(115, 218, 202),
            code_fence: rule,
            code_lang: amber.add_modifier(Modifier::BOLD),
            code_keyword: purple.add_modifier(Modifier::BOLD),
            code_string: green,
            code_comment: dim.add_modifier(Modifier::ITALIC),
            code_number: rgb(255, 158, 100),
            code_type: rgb(42, 195, 222),
            code_gutter: dim,
            code_fn: blue.add_modifier(Modifier::BOLD),
            code_attr: amber,
            quote: rgb(169, 177, 214).add_modifier(Modifier::ITALIC),
            callout_note: sky,
            callout_tip: green.add_modifier(Modifier::BOLD),
            callout_important: purple.add_modifier(Modifier::BOLD),
            callout_warn: amber.add_modifier(Modifier::BOLD),
            callout_caution: red.add_modifier(Modifier::BOLD),
            table_border: rule,
            table_header: sky,
            link_url: dim,
            list_bullet: rgb(125, 207, 255),
            diff_add: green,
            diff_add_inline: green
                .bg(Color::Rgb(34, 66, 44))
                .add_modifier(Modifier::BOLD),
            diff_del: red,
            diff_del_inline: red.bg(Color::Rgb(78, 32, 42)).add_modifier(Modifier::BOLD),
            diff_hunk: sky,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: rgb(125, 207, 255),
            tool_ok: green,
            tool_err: red,
            tool_meta: dim,
            border: rule,
            composer_border: rgb(92, 102, 122),
            border_focus: rgb(125, 207, 255),
            shell_accent: amber.add_modifier(Modifier::BOLD),
            selection: Style::default()
                .fg(Color::Rgb(236, 240, 248))
                .bg(Color::Rgb(42, 48, 60))
                .add_modifier(Modifier::BOLD),
            match_highlight: amber
                .add_modifier(Modifier::BOLD)
                .add_modifier(Modifier::UNDERLINED),
            ctx_ok: green,
            ctx_warn: amber,
            ctx_danger: red.add_modifier(Modifier::BOLD),
            key_hint: sky,
            divider: rule,
            rule,
            selection_marker: sky,
            pill_muted: rgb(142, 152, 172),
            badge_ok: green.add_modifier(Modifier::BOLD),
            badge_warn: amber.add_modifier(Modifier::BOLD),
            badge_err: red.add_modifier(Modifier::BOLD),
            input_focus: sky,
            card_title: blue.add_modifier(Modifier::BOLD),
            gauge_track: rule,
            token_in: rgb(125, 207, 255),
            token_out: green,
            token_cache: amber,
            effort_off: dim,
            effort_low: green,
            effort_medium: rgb(115, 218, 202),
            effort_high: amber,
            effort_xhigh: purple,
            effort_max: red.add_modifier(Modifier::BOLD),
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn truecolor_light() -> Self {
        let rgb = |r: u8, g: u8, b: u8| Style::default().fg(Color::Rgb(r, g, b));
        let rgb_bold = |r: u8, g: u8, b: u8| {
            Style::default()
                .fg(Color::Rgb(r, g, b))
                .add_modifier(Modifier::BOLD)
        };
        let dim = rgb(100, 110, 128);
        let rule = rgb(196, 204, 218);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let indigo = rgb_bold(37, 99, 235);
        let emerald = rgb(22, 128, 61);
        let rose = rgb(190, 24, 60);
        let ochre = rgb(180, 98, 12);
        let violet = rgb(124, 58, 237);
        let teal = rgb(15, 118, 130);
        Self {
            use_color: true,
            preset: ThemePreset::Light,
            is_light: true,
            truecolor: true,
            brand: indigo,
            accent: indigo,
            normal: Style::default(),
            dim,
            bold,
            info: rgb(37, 99, 235),
            success: emerald,
            warn: ochre,
            error: rose.add_modifier(Modifier::BOLD),
            user_bar: indigo,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: indigo.add_modifier(Modifier::UNDERLINED),
            heading_2: teal.add_modifier(Modifier::BOLD),
            heading_3: violet.add_modifier(Modifier::BOLD),
            code_inline: teal,
            code_fence: rule,
            code_lang: ochre.add_modifier(Modifier::BOLD),
            code_keyword: violet.add_modifier(Modifier::BOLD),
            code_string: emerald,
            code_comment: dim.add_modifier(Modifier::ITALIC),
            code_number: ochre,
            code_type: teal,
            code_gutter: dim,
            code_fn: indigo,
            code_attr: ochre,
            quote: dim.add_modifier(Modifier::ITALIC),
            callout_note: indigo,
            callout_tip: emerald.add_modifier(Modifier::BOLD),
            callout_important: violet.add_modifier(Modifier::BOLD),
            callout_warn: ochre.add_modifier(Modifier::BOLD),
            callout_caution: rose.add_modifier(Modifier::BOLD),
            table_border: rule,
            table_header: indigo,
            link_url: dim,
            list_bullet: rgb(37, 99, 235),
            diff_add: emerald,
            diff_add_inline: emerald
                .bg(Color::Rgb(218, 245, 224))
                .add_modifier(Modifier::BOLD),
            diff_del: rose,
            diff_del_inline: rose
                .bg(Color::Rgb(252, 224, 230))
                .add_modifier(Modifier::BOLD),
            diff_hunk: indigo,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: rgb(37, 99, 235),
            tool_ok: emerald,
            tool_err: rose,
            tool_meta: dim,
            border: rule,
            composer_border: rgb(164, 174, 192),
            border_focus: rgb(37, 99, 235),
            shell_accent: ochre.add_modifier(Modifier::BOLD),
            selection: Style::default()
                .fg(Color::Rgb(24, 30, 42))
                .bg(Color::Rgb(228, 235, 248))
                .add_modifier(Modifier::BOLD),
            match_highlight: ochre
                .add_modifier(Modifier::BOLD)
                .add_modifier(Modifier::UNDERLINED),
            ctx_ok: emerald,
            ctx_warn: ochre,
            ctx_danger: rose.add_modifier(Modifier::BOLD),
            key_hint: indigo,
            divider: rule,
            rule,
            selection_marker: indigo,
            pill_muted: rgb(88, 98, 118),
            badge_ok: emerald.add_modifier(Modifier::BOLD),
            badge_warn: ochre.add_modifier(Modifier::BOLD),
            badge_err: rose.add_modifier(Modifier::BOLD),
            input_focus: indigo,
            card_title: indigo,
            gauge_track: rule,
            token_in: rgb(37, 99, 235),
            token_out: emerald,
            token_cache: ochre,
            effort_off: dim,
            effort_low: emerald,
            effort_medium: teal,
            effort_high: ochre,
            effort_xhigh: violet,
            effort_max: rose.add_modifier(Modifier::BOLD),
        }
    }
}
