//! Zebra's bundled release channels: the choice in the add-node dialog and the node's Settings, and
//! the compact channel labels used wherever a node is named. A prerelease channel's database
//! format can differ from Stable's, so switching a node's channel can cost it its chain state,
//! which the choice warns about.

use launcher_types::{NodeKind, NodeProgram, ZebradChannel};
use leptos::prelude::*;

/// Whether a channel is available under the version pins and the browser mock's optional Beta
/// override. Tauri passes `false` for `beta_unavailable`, matching the real backend's pin-only guard.
pub fn channel_available(channel: ZebradChannel, beta_unavailable: bool) -> bool {
    channel.is_available() && !(channel == ZebradChannel::Beta && beta_unavailable)
}

/// Selects an available channel, leaving the current choice alone when `requested` is not
/// available. In particular, an unavailable Beta never turns a draft back into Stable.
pub fn select_channel(
    current: ZebradChannel,
    requested: ZebradChannel,
    beta_unavailable: bool,
) -> ZebradChannel {
    select_channel_if(
        current,
        requested,
        channel_available(requested, beta_unavailable),
    )
}

fn select_channel_if(
    current: ZebradChannel,
    requested: ZebradChannel,
    available: bool,
) -> ZebradChannel {
    if available { requested } else { current }
}

/// Why a channel cannot be picked, if it cannot.
pub fn availability_note(channel: ZebradChannel, beta_unavailable: bool) -> Option<String> {
    availability_note_if(channel, channel_available(channel, beta_unavailable))
}

fn availability_note_if(channel: ZebradChannel, available: bool) -> Option<String> {
    if available {
        return None;
    }
    Some(match channel {
        ZebradChannel::Stable => format!(
            "{} is not available in this build of Zeal.",
            channel.label()
        ),
        ZebradChannel::Beta | ZebradChannel::Nightly => format!(
            "{label} {} is not newer than Stable {}, so {label} cannot be selected.",
            channel.version(),
            ZebradChannel::Stable.version(),
            label = channel.label()
        ),
    })
}

/// The database and maturity warning for a prerelease channel. Its words hold whichever of the
/// channel and Stable is newer: the pins offer the channel only while it is newer, but a node
/// may already run an older one, and a re-pin changes no words.
pub fn channel_warning(channel: ZebradChannel) -> Option<&'static str> {
    match channel {
        ZebradChannel::Stable => None,
        ZebradChannel::Beta => Some(
            "Experimental preview. A node switched between Beta and Stable may sync again from the start: the newer of the two can move its database to a format the older one does not read.",
        ),
        ZebradChannel::Nightly => Some(
            "Experimental development build; expect breaking changes. A node switched between Nightly and Stable may sync again from the start: the newer of the two can move its database to a format the older one does not read.",
        ),
    }
}

/// The version and identifying build metadata shown with a channel choice.
pub fn channel_build(channel: ZebradChannel) -> String {
    match channel {
        ZebradChannel::Stable => format!("zebrad {}", channel.version()),
        ZebradChannel::Beta | ZebradChannel::Nightly => format!(
            "zebrad {} · {} · {}",
            channel.version(),
            channel.short_commit(),
            channel.date()
        ),
    }
}

/// A chip's full identifying metadata, including channels whose compact text hides it.
pub fn channel_tooltip(channel: ZebradChannel) -> String {
    format!(
        "{} · zebrad {} · commit {} · {}",
        channel.label(),
        channel.version(),
        channel.short_commit(),
        channel.date()
    )
}

#[component]
pub fn ZebradChannelChip(channel: ZebradChannel) -> impl IntoView {
    view! {
        <span
            class=format!("chip channel-chip channel-{}", channel.as_str())
            title=channel_tooltip(channel)
        >
            {channel.label()}
        </span>
    }
}

/// The few words for a node's program beside its name: its channel, a release's tag, or
/// "file" for a picked file, whose tooltip says it is unverified ([`ProgramChip`]).
pub fn program_tag(program: &NodeProgram) -> String {
    match (program.channel(), program) {
        (Some(channel), _) => channel.label().to_owned(),
        (None, NodeProgram::Release { tag }) => tag.clone(),
        (None, _) => "file".to_owned(),
    }
}

/// A node's program beside its name: its channel's chip, or [`program_tag`] with the program's
/// label as the tooltip ("zakurad (unverified, picked by you)"). A picked file is not a problem,
/// so its chip stays neutral.
#[component]
pub fn ProgramChip(kind: NodeKind, program: NodeProgram) -> impl IntoView {
    if let Some(channel) = program.channel() {
        return view! { <ZebradChannelChip channel /> }.into_any();
    }
    view! {
        <span class="chip channel-chip" title=program.label(kind)>
            {program_tag(&program)}
        </span>
    }
    .into_any()
}

/// A channel's few words beside its version in the picker.
fn channel_tag(channel: ZebradChannel) -> &'static str {
    match channel {
        ZebradChannel::Stable => "recommended",
        ZebradChannel::Beta => "preview",
        ZebradChannel::Nightly => "development build",
    }
}

/// The one line for the prerelease channels that cannot be picked, instead of a row each:
/// "Beta/Nightly: none newer than Stable". `None` when every prerelease can be picked.
pub fn unavailable_line(unavailable: &[ZebradChannel]) -> Option<String> {
    let names: Vec<&str> = (unavailable.iter())
        .filter(|channel| **channel != ZebradChannel::Stable)
        .map(|channel| channel.label())
        .collect();
    (!names.is_empty()).then(|| format!("{}: none newer than Stable", names.join("/")))
}

/// The database warning for a pick that moves a node from channel `runs` to `picked`: the
/// prerelease's of the two, and none when the channel stays or the node is new (`runs` is
/// `None`).
pub fn switch_warning(runs: Option<ZebradChannel>, picked: ZebradChannel) -> Option<&'static str> {
    let runs = runs.filter(|runs| *runs != picked)?;
    channel_warning(picked).or_else(|| channel_warning(runs))
}

/// One radio line per channel that can be picked: its name, version and a short tag; the
/// channels that cannot collapse to one line ([`unavailable_line`]). Native radios provide the
/// arrow-key behaviour. `runs` is the channel the node runs, `None` for a new node: the database
/// warning shows only when the pick changes it ([`switch_warning`]).
#[component]
pub fn ZebradChannelPicker(
    selected: RwSignal<ZebradChannel>,
    beta_unavailable: bool,
    #[prop(into)] runs: Signal<Option<ZebradChannel>>,
) -> impl IntoView {
    let (available, unavailable): (Vec<_>, Vec<_>) = (ZebradChannel::ALL.into_iter())
        .partition(|channel| channel_available(*channel, beta_unavailable));
    let stable_missing = (!available.contains(&ZebradChannel::Stable))
        .then(|| availability_note(ZebradChannel::Stable, beta_unavailable))
        .flatten();
    view! {
        <div class="channel-picker" role="radiogroup" aria-label="Zebra channel">
            {available
                .into_iter()
                .map(|channel| {
                    view! {
                        <label class="radio channel-row" title=channel_tooltip(channel)>
                            <input
                                type="radio"
                                name="zebrad-channel"
                                value=channel.as_str()
                                prop:checked=move || selected.get() == channel
                                on:change=move |_| {
                                    selected.update(|current| {
                                        *current = select_channel(*current, channel, beta_unavailable);
                                    });
                                }
                            />
                            <strong>{channel.label()}</strong>
                            <span>{channel.version()}</span>
                            <span class="muted">{channel_tag(channel)}</span>
                        </label>
                    }
                })
                .collect_view()}
            {unavailable_line(&unavailable).map(|line| view! { <p class="muted form-note">{line}</p> })}
            {stable_missing.map(|note| view! { <p class="muted form-note">{note}</p> })}
            {move || switch_warning(runs.get(), selected.get()).map(|warning| view! {
                <p class="form-note warn" role="status">{warning}</p>
            })}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_choices_are_selected_and_unavailable_ones_are_not_reset() {
        for requested in ZebradChannel::ALL {
            assert_eq!(
                channel_available(requested, false),
                requested.is_available()
            );
            if requested.is_available() {
                assert_eq!(
                    select_channel(ZebradChannel::Stable, requested, false),
                    requested
                );
            }
            for current in ZebradChannel::ALL {
                assert_eq!(
                    select_channel_if(current, requested, false),
                    current,
                    "an unavailable choice must preserve {current:?}"
                );
            }
        }
    }

    #[test]
    fn the_mock_beta_override_disables_only_beta() {
        for channel in ZebradChannel::ALL {
            assert_eq!(
                channel_available(channel, true),
                channel != ZebradChannel::Beta && channel.is_available()
            );
        }
        for current in ZebradChannel::ALL {
            assert_eq!(
                select_channel(current, ZebradChannel::Beta, true),
                current,
                "forced-unavailable Beta must preserve {current:?}"
            );
            let nightly = ZebradChannel::Nightly;
            assert_eq!(
                select_channel(current, nightly, true),
                if nightly.is_available() {
                    nightly
                } else {
                    current
                }
            );
        }
    }

    #[test]
    fn an_unavailable_prerelease_explains_the_stable_version_rule() {
        for channel in [ZebradChannel::Beta, ZebradChannel::Nightly] {
            let note = availability_note_if(channel, false).expect("the channel is unavailable");
            assert!(note.starts_with(channel.label()), "{note}");
            assert!(note.contains(channel.version()), "{note}");
            assert!(note.contains(ZebradChannel::Stable.version()), "{note}");
            assert!(note.contains("is not newer than Stable"), "{note}");
            assert!(
                note.contains(&format!("so {} cannot be selected", channel.label())),
                "{note}"
            );
        }
        let beta = availability_note_if(ZebradChannel::Beta, false);
        assert_eq!(availability_note(ZebradChannel::Beta, true), beta);
        for channel in ZebradChannel::ALL {
            assert_eq!(availability_note_if(channel, true), None);
            assert_eq!(
                availability_note(channel, false).is_none(),
                channel.is_available()
            );
        }
    }

    #[test]
    fn a_picked_file_is_tagged_file_beside_its_node() {
        let file = NodeProgram::File {
            path: "/opt/zakurad".into(),
        };
        assert_eq!(program_tag(&file), "file");
        let release = NodeProgram::Release {
            tag: "v1.9.1".into(),
        };
        assert_eq!(program_tag(&release), "v1.9.1");
        assert_eq!(program_tag(&NodeProgram::BundledBeta), "Beta");
    }

    #[test]
    fn prereleases_warn_that_a_switch_with_stable_can_cost_a_node_its_state() {
        assert_eq!(channel_warning(ZebradChannel::Stable), None);
        for channel in [ZebradChannel::Beta, ZebradChannel::Nightly] {
            let warning = channel_warning(channel)
                .expect("a prerelease warning")
                .to_lowercase();
            assert!(warning.contains("experimental"), "{warning}");
            assert!(
                warning.contains(&format!(
                    "a node switched between {} and stable may sync again from the start",
                    channel.as_str()
                )),
                "{warning}"
            );
            assert!(
                warning.contains("the newer of the two can move its database to a format"),
                "{warning}"
            );
            // The pins set which is newer, and a re-pin changes no words.
            assert!(!warning.contains("older than stable"), "{warning}");
            assert!(!warning.contains("newer than stable"), "{warning}");
            let build = channel_build(channel);
            assert!(build.contains(channel.version()), "{build}");
            assert!(build.contains(channel.short_commit()), "{build}");
            assert!(build.contains(channel.date()), "{build}");
        }
    }

    /// Step 10: the channels that cannot be picked share one line, and the database warning
    /// shows only when a node's pick changes its channel.
    #[test]
    fn unavailable_channels_share_a_line_and_only_a_switch_warns() {
        use ZebradChannel::*;
        assert_eq!(
            unavailable_line(&[Beta, Nightly]).as_deref(),
            Some("Beta/Nightly: none newer than Stable")
        );
        assert_eq!(
            unavailable_line(&[Nightly]).as_deref(),
            Some("Nightly: none newer than Stable")
        );
        assert_eq!(unavailable_line(&[]), None);
        assert_eq!(switch_warning(None, Nightly), None);
        assert_eq!(switch_warning(Some(Beta), Beta), None);
        assert_eq!(switch_warning(Some(Stable), Beta), channel_warning(Beta));
        assert_eq!(
            switch_warning(Some(Nightly), Stable),
            channel_warning(Nightly)
        );
    }
}
