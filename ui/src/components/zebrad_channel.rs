//! Zebra's bundled release channels: the choice in the add-node dialog and Node settings, and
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

/// The database and maturity warning for a prerelease channel. Both prerelease pins are older
/// than Stable, whose database format they cannot read, so the warning is about switching a
/// Stable node to them; a test fails once a pin is no longer older.
pub fn channel_warning(channel: ZebradChannel) -> Option<&'static str> {
    match channel {
        ZebradChannel::Stable => None,
        ZebradChannel::Beta => Some(
            "Experimental preview, older than Stable. Stable moves a node's database to a newer format that this Beta cannot read: a Stable node switched to Beta syncs again from the start.",
        ),
        ZebradChannel::Nightly => Some(
            "Experimental development build, older than Stable; expect breaking changes. Stable moves a node's database to a newer format that this Nightly cannot read: a Stable node switched to Nightly syncs again from the start.",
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
/// "unverified" for a picked file.
pub fn program_tag(program: &NodeProgram) -> String {
    match (program.channel(), program) {
        (Some(channel), _) => channel.label().to_owned(),
        (None, NodeProgram::Release { tag }) => tag.clone(),
        (None, _) => "unverified".to_owned(),
    }
}

/// A node's program beside its name: its channel's chip, or [`program_tag`] with the program's
/// label as the tooltip ("zakurad (unverified, picked by you)").
#[component]
pub fn ProgramChip(kind: NodeKind, program: NodeProgram) -> impl IntoView {
    if let Some(channel) = program.channel() {
        return view! { <ZebradChannelChip channel /> }.into_any();
    }
    let picked = matches!(program, NodeProgram::File { .. });
    view! {
        <span class="chip channel-chip" class:program-file=picked title=program.label(kind)>
            {program_tag(&program)}
        </span>
    }
    .into_any()
}

/// Native radios provide the arrow-key behavior and disabled semantics of the channel group.
#[component]
pub fn ZebradChannelPicker(
    selected: RwSignal<ZebradChannel>,
    beta_unavailable: bool,
) -> impl IntoView {
    view! {
        <div class="channel-picker">
            <div class="channel-options" role="radiogroup" aria-label="Zebra channel">
                {ZebradChannel::ALL
                    .into_iter()
                    .map(|channel| {
                        let available = channel_available(channel, beta_unavailable);
                        let description_id =
                            format!("add-node-channel-{}-description", channel.as_str());
                        let note = availability_note(channel, beta_unavailable);
                        let guidance = channel_warning(channel).unwrap_or(
                            "The tested release bundled with Zeal, recommended for everyday use.",
                        );
                        view! {
                            <label
                                class="channel-option"
                                class:selected=move || selected.get() == channel
                                class:unavailable=!available
                            >
                                <input
                                    type="radio"
                                    name="add-node-zebrad-channel"
                                    value=channel.as_str()
                                    prop:checked=move || selected.get() == channel
                                    disabled=!available
                                    aria-describedby=description_id.clone()
                                    on:change=move |_| {
                                        selected.update(|current| {
                                            *current = select_channel(*current, channel, beta_unavailable);
                                        });
                                    }
                                />
                                <span class="channel-option-body" id=description_id>
                                    <span class="channel-option-heading">
                                        <strong>{channel.label()}</strong>
                                        {(channel == ZebradChannel::Stable)
                                            .then(|| view! { <span class="chip">"Recommended"</span> })}
                                    </span>
                                    <span class="channel-option-version">{channel_build(channel)}</span>
                                    <span class="channel-option-guidance">{guidance}</span>
                                    {note.map(|note| {
                                        view! { <span class="channel-option-unavailable">{note}</span> }
                                    })}
                                </span>
                            </label>
                        }
                    })
                    .collect_view()}
            </div>
            <p class="muted form-note">
                "A newer zebrad may upgrade the node's database for good: try another channel on a separate node."
            </p>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use launcher_types::semver_newer;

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
    fn a_picked_file_is_named_unverified_beside_its_node() {
        let file = NodeProgram::File {
            path: "/opt/zakurad".into(),
        };
        assert_eq!(program_tag(&file), "unverified");
        let release = NodeProgram::Release {
            tag: "v1.9.1".into(),
        };
        assert_eq!(program_tag(&release), "v1.9.1");
        assert_eq!(program_tag(&NodeProgram::BundledBeta), "Beta");
    }

    #[test]
    fn prereleases_warn_that_they_are_older_than_stable_and_cost_a_stable_node_its_state() {
        assert_eq!(channel_warning(ZebradChannel::Stable), None);
        for channel in [ZebradChannel::Beta, ZebradChannel::Nightly] {
            assert_eq!(
                semver_newer(ZebradChannel::Stable.version(), channel.version()),
                Some(true),
                "the {channel:?} warning says it is older than Stable: reword it for the new pin"
            );
            let warning = channel_warning(channel)
                .expect("a prerelease warning")
                .to_lowercase();
            assert!(warning.contains("experimental"), "{warning}");
            assert!(warning.contains("older than stable"), "{warning}");
            assert!(warning.contains("database"), "{warning}");
            assert!(
                warning.contains(&format!("a stable node switched to {}", channel.as_str())),
                "{warning}"
            );
            assert!(warning.contains("syncs again from the start"), "{warning}");
            let build = channel_build(channel);
            assert!(build.contains(channel.version()), "{build}");
            assert!(build.contains(channel.short_commit()), "{build}");
            assert!(build.contains(channel.date()), "{build}");
        }
    }
}
