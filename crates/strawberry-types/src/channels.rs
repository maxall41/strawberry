use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};

use crate::Dimension;

/// Returned for the lost channels of a selection that follows every channel, which has none.
static NO_CHANNELS: ChannelSet = ChannelSet(BTreeSet::new());

/// Return the label of a zero-based channel index, such as "C4" for index 3.
#[must_use]
pub fn describe_channel(channel: usize) -> String {
    format!("{}{}", Dimension::C.get_label(), channel.saturating_add(1))
}

/// Describe channels as the subject of a sentence, such as "C4 is" or "C3 C4 are".
fn describe_channels_with_verb(channels: &ChannelSet) -> String {
    let verb = if channels.len() == 1 { "is" } else { "are" };
    format!("{channels} {verb}")
}

/// Describe selected channels that a tool's input no longer has, such as
/// "C4 is no longer in the input".
#[must_use]
pub fn describe_lost_channels(lost: &ChannelSet) -> String {
    format!(
        "{} no longer in the input",
        describe_channels_with_verb(lost)
    )
}

/// Zero-based channel indices, kept sorted because they are displayed and saved in order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelSet(BTreeSet<usize>);

impl ChannelSet {
    /// Create the set holding only `channel`.
    #[must_use]
    pub fn single(channel: usize) -> Self {
        Self(BTreeSet::from([channel]))
    }

    /// Return whether the set holds `channel`.
    #[must_use]
    pub fn contains(&self, channel: usize) -> bool {
        self.0.contains(&channel)
    }

    /// Return the number of channels in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Return whether the set holds no channels.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Iterate over the channels in ascending order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = usize> + ExactSizeIterator + '_ {
        self.0.iter().copied()
    }

    /// Check that every channel lies in an input of `channel_count` channels.
    ///
    /// # Errors
    /// Returns an error naming the channels the input lacks.
    pub fn ensure_within_input(&self, channel_count: usize) -> Result<()> {
        let outside: Self = self.0.range(channel_count..).copied().collect();
        let noun = if channel_count == 1 {
            "channel"
        } else {
            "channels"
        };
        ensure!(
            outside.is_empty(),
            "{} not in its input, which has {channel_count} {noun}",
            describe_channels_with_verb(&outside)
        );
        Ok(())
    }
}

impl FromIterator<usize> for ChannelSet {
    /// Collect channel indices into a set.
    fn from_iter<I: IntoIterator<Item = usize>>(channels: I) -> Self {
        Self(channels.into_iter().collect())
    }
}

impl Extend<usize> for ChannelSet {
    /// Add channel indices to the set.
    fn extend<I: IntoIterator<Item = usize>>(&mut self, channels: I) {
        self.0.extend(channels);
    }
}

impl Display for ChannelSet {
    /// Write the channels as a compact list, such as "C1 C2 C5–C7"; runs of three or more
    /// channels become ranges.
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        let mut channels = self.iter().peekable();
        while let Some(first) = channels.next() {
            let mut last = first;
            while let Some(next) = channels.next_if(|&next| Some(next) == last.checked_add(1)) {
                last = next;
            }
            if last.saturating_sub(first) >= 2 {
                parts.push(format!(
                    "{}–{}",
                    describe_channel(first),
                    describe_channel(last)
                ));
            } else {
                parts.extend((first..=last).map(describe_channel));
            }
        }
        write!(f, "{}", parts.join(" "))
    }
}

/// The channels a tool processes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ChannelSelection {
    /// Every channel of the input, including channels it gains later.
    #[default]
    All,
    /// Only the listed channels, which may be none.
    Only {
        channels: ChannelSet,
        /// Selected channels the input no longer has; they stay deselected if it regains them.
        lost: ChannelSet,
    },
}

impl ChannelSelection {
    /// Build a selection from its saved channels, where `None` means every channel.
    #[must_use]
    pub fn from_saved(saved: Option<ChannelSet>) -> Self {
        saved.map_or(Self::All, |channels| Self::Only {
            channels,
            lost: ChannelSet::default(),
        })
    }

    /// Return the channels to save, or `None` when the selection follows every channel.
    #[must_use]
    pub const fn get_saved_channels(&self) -> Option<&ChannelSet> {
        match self {
            Self::All => None,
            Self::Only { channels, .. } => Some(channels),
        }
    }

    /// Return whether the selection holds no channels, which bypasses the tool.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::All => false,
            Self::Only { channels, .. } => channels.is_empty(),
        }
    }
}

/// A tool's channel selection together with the channel count of the input it last received.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolChannels {
    /// Selected channels
    selection: ChannelSelection,
    /// Channels in the input this tool received on the pipeline's last visit, or `None` before
    /// a pass after the latest image load reached it.
    input_channel_count: Option<usize>,
}

impl ToolChannels {
    /// Create channels with a selection whose input has not been seen yet.
    #[must_use]
    pub const fn new(selection: ChannelSelection) -> Self {
        Self {
            selection,
            input_channel_count: None,
        }
    }

    /// Return the selected channels.
    #[must_use]
    pub const fn get_selection(&self) -> &ChannelSelection {
        &self.selection
    }

    /// Return the number of channels in the tool's input, or `None` before a pass reaches it.
    #[must_use]
    pub const fn get_input_channel_count(&self) -> Option<usize> {
        self.input_channel_count
    }

    /// Return the selected channels the input no longer has.
    #[must_use]
    pub fn get_lost_channels(&self) -> &ChannelSet {
        match &self.selection {
            ChannelSelection::All => &NO_CHANNELS,
            ChannelSelection::Only { lost, .. } => lost,
        }
    }

    /// Record the number of channels in the input the pipeline is giving this tool.
    pub const fn record_input_channel_count(&mut self, input_channel_count: usize) {
        self.input_channel_count = Some(input_channel_count);
    }

    /// Forget the input's channel count until the next pass reaches the tool, as after a load.
    pub const fn reset_input_channel_count(&mut self) {
        self.input_channel_count = None;
    }

    /// Move selected channels the input lacks into `lost`, and clear the warning for lost
    /// channels it has regained without selecting them again. Returns only the channels newly
    /// moved into `lost`.
    pub fn deselect_missing_channels(&mut self) -> ChannelSet {
        let (Some(count), ChannelSelection::Only { channels, lost }) =
            (self.input_channel_count, &mut self.selection)
        else {
            return ChannelSet::default();
        };
        lost.0.retain(|&channel| channel >= count);
        let newly_lost = ChannelSet(channels.0.split_off(&count));
        lost.extend(newly_lost.iter());
        newly_lost
    }

    /// Check that the input has every selected channel, without changing the selection.
    ///
    /// # Errors
    /// Returns an error naming the selected channels the input lacks.
    pub fn ensure_channels_in_input(&self) -> Result<()> {
        match (self.input_channel_count, &self.selection) {
            (Some(count), ChannelSelection::Only { channels, .. }) => {
                channels.ensure_within_input(count)
            }
            _ => Ok(()),
        }
    }

    /// Return the selected channels the input has; every channel of the input for `All`.
    #[must_use]
    pub fn get_processed_channels(&self) -> ChannelSet {
        let count = self.input_channel_count.unwrap_or_default();
        match &self.selection {
            ChannelSelection::All => (0..count).collect(),
            ChannelSelection::Only { channels, .. } => channels.0.range(..count).copied().collect(),
        }
    }

    /// Select or deselect one channel of the input. Selecting every channel returns to `All`,
    /// which also clears the lost-channel warning.
    ///
    /// # Errors
    /// Returns an error if the input's channels are unknown or the input lacks `channel`.
    pub fn toggle_channel(&mut self, channel: usize) -> Result<()> {
        let count = self
            .input_channel_count
            .context("The tool's input channels are not known yet")?;
        ChannelSet::single(channel).ensure_within_input(count)?;
        if self.selection == ChannelSelection::All {
            self.selection = ChannelSelection::Only {
                channels: (0..count).collect(),
                lost: ChannelSet::default(),
            };
        }
        if let ChannelSelection::Only { channels, .. } = &mut self.selection {
            if !channels.0.remove(&channel) {
                channels.0.insert(channel);
            }
            if (0..count).all(|selected| channels.contains(selected)) {
                self.selection = ChannelSelection::All;
            }
        }
        Ok(())
    }

    /// Clear the warning about selected channels the input no longer has.
    pub fn dismiss_lost_channels(&mut self) {
        if let ChannelSelection::Only { lost, .. } = &mut self.selection {
            lost.0.clear();
        }
    }
}

/// How a tool that takes a channel selection caches its results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelCaching {
    /// One cache entry covers every selected channel, so any change to the selection reruns
    /// the tool; for tools whose results combine channels, such as the Counter.
    Together,
    /// Each channel has its own cache entry, so only channels whose input or selection changed
    /// are processed again; for tools whose output plane depends only on the same input plane.
    Separately,
}

/// Whether a tool kind takes a channel selection and, if it does, how it caches its results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelHandling {
    /// The tool receives every channel and chooses channels with its own controls, so it has
    /// no channel selection; its result replaces the collection and may change the channel count.
    WholeInput,
    /// The pipeline gives the tool only its selected channels and passes the others through.
    Selected(ChannelCaching),
}

/// Names one entry in a tool's output cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheSlot {
    /// The single entry for everything the tool processes in one run: the whole input for
    /// whole-input tools, or the selected channels for tools caching them together.
    Together,
    /// The entry for one channel, for tools that cache channels separately.
    Channel(usize),
}
