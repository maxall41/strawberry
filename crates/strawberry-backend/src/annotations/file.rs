use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufReader, BufWriter, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use strawberry_types::{
    AnnotationGrid, AnnotationLayerKind, AnnotationRecords, CountAnnotations, CountData,
    ImageCollection, PerPosition, Position, PositionTraces, Shape,
};

use super::super::utils::file_io::write_artifact;

const FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct AnnotationFile {
    version: u32,
    name: String,
    grid: AnnotationGrid,
    extent: GridExtent,
    #[serde(flatten)]
    payload: LayerPayload,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LayerPayload {
    Counts {
        types: Vec<CountTypeEntry>,
        positions: Vec<PositionEntry<CountGroups>>,
    },
    Traces {
        positions: Vec<PositionEntry<Vec<TracePath>>>,
    },
}

#[derive(Serialize, Deserialize)]
struct CountTypeEntry {
    id: u16,
    name: String,
}

#[derive(Serialize, Deserialize)]
struct CountGroup {
    type_id: u16,
    markers: Vec<CountData>,
}

type CountGroups = Vec<CountGroup>;
type TracePath = Vec<Vec<(u64, u64)>>;

#[derive(Serialize, Deserialize)]
struct PositionEntry<T> {
    position: FilePosition,
    width: u32,
    height: u32,
    records: T,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct FilePosition {
    t: usize,
    z: usize,
    y: usize,
    x: usize,
}

impl From<Position> for FilePosition {
    /// Encode the four stack axes explicitly.
    fn from(position: Position) -> Self {
        Self {
            t: position.t,
            z: position.z,
            y: position.y,
            x: position.x,
        }
    }
}

impl From<FilePosition> for Position {
    /// Restore a saved stack position.
    fn from(position: FilePosition) -> Self {
        Self {
            t: position.t,
            z: position.z,
            y: position.y,
            x: position.x,
        }
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct GridExtent {
    t: usize,
    z: usize,
    y: usize,
    x: usize,
}

impl From<Shape> for GridExtent {
    /// Record position extents without the channel axis.
    fn from(shape: Shape) -> Self {
        Self {
            t: shape.t,
            z: shape.z,
            y: shape.y,
            x: shape.x,
        }
    }
}

pub(super) struct LoadedLayer {
    pub(super) name: String,
    pub(super) records: AnnotationRecords,
}

/// Write one complete annotation layer without replacing an existing file on failure.
pub(super) fn save_layer(
    path: &Path,
    name: &str,
    grid: AnnotationGrid,
    images: &ImageCollection,
    records: &AnnotationRecords,
) -> Result<()> {
    ensure_extension(path, records.kind())?;
    let payload = match records {
        AnnotationRecords::Counts(counts) => {
            let positions = counts
                .counts
                .iter()
                .filter(|(_, groups)| groups.values().any(|markers| !markers.is_empty()))
                .map(|(position, groups)| {
                    let mut groups: Vec<_> = groups
                        .iter()
                        .filter(|(_, markers)| !markers.is_empty())
                        .map(|(&type_id, markers)| CountGroup {
                            type_id,
                            markers: markers.clone(),
                        })
                        .collect();
                    groups.sort_unstable_by_key(|group| group.type_id);
                    PositionEntry::new(images, position, groups)
                })
                .collect::<Result<_>>()?;
            let mut types: Vec<_> = counts
                .names
                .iter()
                .map(|(&id, name)| CountTypeEntry {
                    id,
                    name: name.clone(),
                })
                .collect();
            types.sort_unstable_by_key(|entry| entry.id);
            LayerPayload::Counts { types, positions }
        }
        AnnotationRecords::Traces(traces) => {
            let positions = traces
                .iter()
                .filter(|(_, traces)| !traces.paths.is_empty())
                .map(|(position, traces)| {
                    PositionEntry::new(images, position, traces.paths.clone())
                })
                .collect::<Result<_>>()?;
            LayerPayload::Traces { positions }
        }
    };
    let document = AnnotationFile {
        version: FORMAT_VERSION,
        name: name.to_owned(),
        grid,
        extent: images.get_shape().into(),
        payload,
    };
    write_artifact(path, |file| {
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, &document)?;
        writer.flush()?;
        Ok(())
    })
}

/// Parse and validate a complete file before returning any records to the editor.
pub(super) fn load_layer(
    path: &Path,
    grid: AnnotationGrid,
    images: &ImageCollection,
) -> Result<LoadedLayer> {
    let file = File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
    let document: AnnotationFile =
        serde_json::from_reader(BufReader::new(file)).context("Invalid annotation file")?;
    ensure!(
        document.version == FORMAT_VERSION,
        "Unsupported annotation format version {}",
        document.version
    );
    ensure!(
        document.grid == grid,
        "The saved annotations use a different grid"
    );
    ensure!(
        document.extent == GridExtent::from(images.get_shape()),
        "The saved annotations use different stack dimensions"
    );
    ensure!(!document.name.trim().is_empty(), "The layer name is empty");
    let records = match document.payload {
        LayerPayload::Counts { types, positions } => {
            ensure_extension(path, AnnotationLayerKind::Counts)?;
            read_count_positions(types, positions, images)?
        }
        LayerPayload::Traces { positions } => {
            ensure_extension(path, AnnotationLayerKind::Traces)?;
            read_trace_positions(positions, images)?
        }
    };
    Ok(LoadedLayer {
        name: document.name,
        records,
    })
}

/// Reconstruct count records after checking types, dimensions, and pixel bounds.
fn read_count_positions(
    types: Vec<CountTypeEntry>,
    positions: Vec<PositionEntry<CountGroups>>,
    images: &ImageCollection,
) -> Result<AnnotationRecords> {
    let mut names = HashMap::new();
    for CountTypeEntry { id, name } in types {
        ensure!(!name.trim().is_empty(), "A count type has an empty name");
        ensure!(
            names.insert(id, name).is_none(),
            "Duplicate count type {id}"
        );
    }
    let mut counts = PerPosition::<HashMap<u16, Vec<CountData>>>::default();
    let mut seen = HashSet::new();
    for entry in positions {
        let position = entry.validate(&mut seen, images)?;
        for group in &entry.records {
            ensure!(
                names.contains_key(&group.type_id),
                "Unknown count type {}",
                group.type_id
            );
            ensure!(
                group
                    .markers
                    .iter()
                    .all(|marker| entry.contains_point(marker.position)),
                "A count is outside the image at {position:?}"
            );
        }
        let groups = counts.get_position_mut(position);
        for CountGroup { type_id, markers } in entry.records {
            ensure!(
                groups.insert(type_id, markers).is_none(),
                "Duplicate count type {type_id} at {position:?}"
            );
        }
    }
    Ok(AnnotationRecords::Counts(CountAnnotations {
        counts,
        names,
        visibility: HashMap::new(),
    }))
}

/// Reconstruct paths while preserving segment order and checking every point.
fn read_trace_positions(
    positions: Vec<PositionEntry<Vec<TracePath>>>,
    images: &ImageCollection,
) -> Result<AnnotationRecords> {
    let mut traces = PerPosition::default();
    let mut seen = HashSet::new();
    for entry in positions {
        let position = entry.validate(&mut seen, images)?;
        for path in &entry.records {
            ensure!(!path.is_empty(), "An empty path was saved at {position:?}");
            for segment in path {
                ensure!(
                    segment.len() >= 2 && segment.iter().all(|&point| entry.contains_point(point)),
                    "A trace segment is invalid at {position:?}"
                );
            }
        }
        *traces.get_position_mut(position) = PositionTraces {
            paths: entry.records,
            current_path_segments: Vec::new(),
        };
    }
    Ok(AnnotationRecords::Traces(traces))
}

/// Verify the filename suffix agrees with the annotation kind.
fn ensure_extension(path: &Path, kind: AnnotationLayerKind) -> Result<()> {
    let expected = match kind {
        AnnotationLayerKind::Counts => "sbcounts",
        AnnotationLayerKind::Traces => "sbtraces",
    };
    ensure!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case(expected)),
        "Choose an annotation file ending in .{expected}"
    );
    Ok(())
}

impl<T> PositionEntry<T> {
    /// Pair position records with their source plane size.
    fn new(images: &ImageCollection, position: Position, records: T) -> Result<Self> {
        let (width, height) = get_plane_dimensions(images, position)?;
        Ok(Self {
            position: position.into(),
            width,
            height,
            records,
        })
    }

    /// Verify this entry represents a unique, geometrically compatible plane.
    fn validate(&self, seen: &mut HashSet<Position>, images: &ImageCollection) -> Result<Position> {
        let position: Position = self.position.into();
        ensure!(
            seen.insert(position),
            "Duplicate annotation position: {position:?}"
        );
        ensure!(
            get_plane_dimensions(images, position)? == (self.width, self.height),
            "Annotation image dimensions differ at {position:?}"
        );
        Ok(position)
    }

    /// Return whether the point falls inside the saved plane.
    fn contains_point(&self, (x, y): (u64, u64)) -> bool {
        x < u64::from(self.width) && y < u64::from(self.height)
    }
}

/// Return the common pixel dimensions of the channels at a position.
fn get_plane_dimensions(images: &ImageCollection, position: Position) -> Result<(u32, u32)> {
    images
        .get_plane(position.with_channel(0))
        .map(|image| image.dimensions())
        .with_context(|| format!("Annotation position is outside the image: {position:?}"))
}
