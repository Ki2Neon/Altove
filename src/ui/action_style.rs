use gpui::{Rgba, StatefulInteractiveElement, StyleRefinement, Styled};

use super::Command;

pub(super) fn for_command(command: Command) -> bool {
    matches!(
        command,
        Command::CloseTab
            | Command::ClearSelection
            | Command::Delete
            | Command::DeletePermanently
            | Command::EmptyRecycleBin
            | Command::DisconnectNetworkDrive
    )
}

pub(super) fn highlight<E: StatefulInteractiveElement>(control: E) -> E {
    highlight_with(control, crate::theme::action_highlight())
}

pub(super) fn highlight_with<E: StatefulInteractiveElement>(control: E, colors: (Rgba, Rgba)) -> E {
    control
        .hover(move |style| paint(style, colors))
        .focus(move |style| paint(style, colors))
        .active(move |style| paint(style, colors))
}

fn paint(style: StyleRefinement, (background, foreground): (Rgba, Rgba)) -> StyleRefinement {
    style.bg(background).text_color(foreground)
}
