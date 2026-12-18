// The folder rules from the plan, one test each

use musichub_sync_core::plan::{plan, Action, DiskFile, IndexEntry, Kind, ProjectRef, SkipReason, TrackRef};
use musichub_sync_core::remote::{Project, Stem, State, Track, Version};

const NOW: u64 = 1_000_000;
const OLD: u64 = NOW - 3600;

fn version(id: &str, number: u32, label: &str, size: u64) -> Version {
    Version {
        id: id.into(),
        version_number: number,
        label: Some(label.into()),
        original_file_name: "bounce.wav".into(),
        file_size: size,
        sha256: Some(format!("hash-{id}")),
    }
}

fn stem(id: &str, name: &str, size: u64, sha: &str) -> Stem {
    Stem { id: id.into(), name: name.into(), original_file_name: format!("{name}.wav"), file_size: size, sha256: Some(sha.into()) }
}

// Tiefgang › Nachtbus with V1 "Rough Mix" and the stem Drums
fn hub() -> State {
    State {
        projects: vec![Project {
            id: "p1".into(),
            name: "Tiefgang".into(),
            can_upload: true,
            tracks: vec![Track {
                id: "t1".into(),
                name: "Nachtbus".into(),
                versions: vec![version("v1", 1, "Rough Mix", 100)],
                stems: vec![stem("s1", "Drums", 50, "drums-1")],
            }],
        }],
    }
}

const V1: &str = "Tiefgang/Nachtbus/Versionen/v1 Rough Mix.wav";
const DRUMS: &str = "Tiefgang/Nachtbus/Stems/Drums.wav";

fn file(path: &str, size: u64, modified: u64, sha: Option<&str>) -> DiskFile {
    DiskFile { path: path.into(), size, modified, sha256: sha.map(Into::into) }
}

fn entry(path: &str, kind: Kind, id: &str, size: u64, sha: &str) -> IndexEntry {
    IndexEntry { path: path.into(), kind, remote_id: id.into(), size, modified: OLD, sha256: Some(sha.into()) }
}

// Both sides as they were after the last sync
fn synced() -> (Vec<IndexEntry>, Vec<DiskFile>) {
    (
        vec![entry(V1, Kind::Version, "v1", 100, "hash-v1"), entry(DRUMS, Kind::Stem, "s1", 50, "drums-1")],
        vec![file(V1, 100, OLD, None), file(DRUMS, 50, OLD, None)],
    )
}

#[test]
fn a_fresh_folder_gets_everything_from_the_hub() {
    let actions = plan(&hub(), &[], &[], NOW);
    assert_eq!(
        actions,
        vec![
            Action::Download { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s1".into() },
            Action::Download { path: V1.into(), kind: Kind::Version, remote_id: "v1".into() },
        ]
    );
}

#[test]
fn nothing_changed_nothing_to_do() {
    let (index, disk) = synced();
    assert_eq!(plan(&hub(), &index, &disk, NOW), vec![]);
}

#[test]
fn files_already_there_are_only_remembered() {
    let disk = vec![file(V1, 100, OLD, Some("hash-v1")), file(DRUMS, 50, OLD, Some("drums-1"))];
    let actions = plan(&hub(), &[], &disk, NOW);
    assert!(actions.contains(&Action::Remember { path: V1.into(), kind: Kind::Version, remote_id: "v1".into(), sha256: Some("hash-v1".into()) }));
    assert!(actions.contains(&Action::Remember { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s1".into(), sha256: Some("drums-1".into()) }));
}

#[test]
fn a_new_bounce_in_versionen_becomes_a_new_version() {
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", 120, OLD, Some("x")));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::UploadVersion {
            path: "Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav".into(),
            track: TrackRef::Existing("t1".into()),
            label: Some("Nachtbus Final".into()),
            parent_version_id: None,
        }]
    );
}

#[test]
fn regression_a_folder_differing_only_in_case_goes_into_the_existing_project_and_track() {
    let (mut index, mut disk) = synced();
    for (e, d) in index.iter_mut().zip(&mut disk) {
        e.path = e.path.replace("Tiefgang/Nachtbus", "tiefgang/nachtbus");
        d.path.clone_from(&e.path);
    }
    disk.push(file("tiefgang/nachtbus/Versionen/Nachtbus Final.wav", 120, OLD, Some("x")));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::UploadVersion {
            path: "tiefgang/nachtbus/Versionen/Nachtbus Final.wav".into(),
            track: TrackRef::Existing("t1".into()),
            label: Some("Nachtbus Final".into()),
            parent_version_id: None,
        }]
    );
}

#[test]
fn a_bounce_still_being_written_waits() {
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", 120, NOW - 1, None));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::Skip { path: "Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav".into(), reason: SkipReason::Busy }]
    );
}

#[test]
fn saving_over_a_version_makes_a_new_one_on_top() {
    let (index, mut disk) = synced();
    disk[0] = file(V1, 130, OLD + 60, Some("new"));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::UploadVersion {
            path: V1.into(),
            track: TrackRef::Existing("t1".into()),
            label: Some("Rough Mix".into()),
            parent_version_id: Some("v1".into()),
        }]
    );
}

#[test]
fn regression_a_file_touched_without_new_content_does_not_go_up_again() {
    let (index, mut disk) = synced();
    disk[0] = file(V1, 100, OLD + 60, Some("hash-v1"));
    disk[1] = file(DRUMS, 50, OLD + 60, Some("drums-1"));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![
            Action::Remember { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s1".into(), sha256: Some("drums-1".into()) },
            Action::Remember { path: V1.into(), kind: Kind::Version, remote_id: "v1".into(), sha256: Some("hash-v1".into()) },
        ]
    );
}

#[test]
fn saving_over_a_stem_gives_it_a_new_file() {
    let (index, mut disk) = synced();
    disk[1] = file(DRUMS, 40, OLD + 60, Some("drums-cut"));
    assert_eq!(plan(&hub(), &index, &disk, NOW), vec![Action::ReplaceStem { path: DRUMS.into(), track_id: "t1".into(), stem_id: "s1".into() }]);
}

#[test]
fn a_stem_changed_on_both_sides_keeps_the_hubs_file_and_puts_the_local_one_aside() {
    let (index, mut disk) = synced();
    disk[1] = file(DRUMS, 40, OLD + 60, Some("drums-cut"));
    let mut state = hub();
    state.projects[0].tracks[0].stems[0] = stem("s1", "Drums", 45, "drums-2");
    assert_eq!(
        plan(&state, &index, &disk, NOW),
        vec![Action::KeepAside { path: DRUMS.into(), to: "Tiefgang/Nachtbus/Stems/Drums (lokal).wav".into(), kind: Kind::Stem, remote_id: "s1".into() }]
    );
}

#[test]
fn a_synced_file_renamed_to_lokal_stays_and_the_hubs_file_comes_back() {
    let (index, mut disk) = synced();
    disk[0] = file("Tiefgang/Nachtbus/Versionen/v1 Rough Mix (lokal).wav", 100, OLD, Some("hash-v1"));
    disk[1] = file("Tiefgang/Nachtbus/Stems/Drums (lokal).wav", 50, OLD, Some("drums-1"));
    let actions = plan(&hub(), &index, &disk, NOW);
    assert!(actions.contains(&Action::Download { path: V1.into(), kind: Kind::Version, remote_id: "v1".into() }), "{actions:?}");
    assert!(actions.contains(&Action::Download { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s1".into() }));
    assert!(!actions.iter().any(|a| matches!(a, Action::Relabel { .. } | Action::TrashRemote { .. } | Action::UploadVersion { .. })), "{actions:?}");
}

#[test]
fn copies_put_aside_stay_local() {
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Nachtbus/Stems/Drums (lokal).wav", 70, OLD, None));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::Skip { path: "Tiefgang/Nachtbus/Stems/Drums (lokal).wav".into(), reason: SkipReason::LocalOnly }]
    );
}

#[test]
fn a_stem_replaced_in_the_hub_comes_down_again() {
    let (index, disk) = synced();
    let mut state = hub();
    state.projects[0].tracks[0].stems[0] = stem("s1", "Drums", 40, "drums-2");
    assert_eq!(plan(&state, &index, &disk, NOW), vec![Action::Download { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s1".into() }]);
}

#[test]
fn regression_an_untouched_stem_readded_in_the_hub_under_the_same_name_is_not_put_aside() {
    let (index, disk) = synced();
    let mut state = hub();
    state.projects[0].tracks[0].stems[0] = stem("s2", "Drums", 40, "drums-2");
    assert_eq!(plan(&state, &index, &disk, NOW), vec![Action::Download { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s2".into() }]);
}

#[test]
fn a_new_file_in_stems_becomes_a_stem() {
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Nachtbus/Stems/Bass.wav", 70, OLD, None));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::UploadStem { dir: None, path: "Tiefgang/Nachtbus/Stems/Bass.wav".into(), track: TrackRef::Existing("t1".into()), name: "Bass".into() }]
    );
}

#[test]
fn a_mix_dropped_on_the_project_becomes_a_track() {
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Kind sein.wav", 70, OLD, None));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::UploadVersion {
            path: "Tiefgang/Kind sein.wav".into(),
            track: TrackRef::New { project: ProjectRef::Existing("p1".into()), name: "Kind sein".into() },
            label: None,
            parent_version_id: None,
        }]
    );
}

#[test]
fn new_folders_become_tracks_and_projects() {
    let (index, mut disk) = synced();
    disk.push(file("Demos 2026/Skizze/Versionen/v1 Idee.wav", 70, OLD, None));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::UploadVersion {
            path: "Demos 2026/Skizze/Versionen/v1 Idee.wav".into(),
            track: TrackRef::New { project: ProjectRef::New("Demos 2026".into()), name: "Skizze".into() },
            label: Some("Idee".into()),
            parent_version_id: None,
        }]
    );
}

#[test]
fn renaming_a_version_file_changes_its_label() {
    let (index, mut disk) = synced();
    disk[0] = file("Tiefgang/Nachtbus/Versionen/v1 Final.wav", 100, OLD + 5, Some("hash-v1"));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::Relabel {
            from: V1.into(),
            to: "Tiefgang/Nachtbus/Versionen/v1 Final.wav".into(),
            version_id: "v1".into(),
            label: Some("Final".into()),
        }]
    );
}

#[test]
fn a_renamed_version_file_with_other_content_is_a_new_version_not_a_relabel() {
    let (index, mut disk) = synced();
    disk[0] = file("Tiefgang/Nachtbus/Versionen/v1 Final.wav", 100, OLD + 5, Some("changed"));
    let actions = plan(&hub(), &index, &disk, NOW);
    assert!(!actions.iter().any(|a| matches!(a, Action::Relabel { .. })), "{actions:?}");
    assert!(actions.contains(&Action::TrashRemote { path: V1.into(), kind: Kind::Version, remote_id: "v1".into() }));
    assert!(actions.contains(&Action::UploadVersion {
        path: "Tiefgang/Nachtbus/Versionen/v1 Final.wav".into(),
        track: TrackRef::Existing("t1".into()),
        label: Some("Final".into()),
        parent_version_id: None,
    }));
}

#[test]
fn a_relabel_sticks_to_the_version_with_that_number() {
    // v1 and v2 hold the same bytes; v1's file is deleted, v2's renamed
    let mut state = hub();
    state.projects[0].tracks[0].versions = vec![version("v1", 1, "Take", 100), version("v2", 2, "Take", 100)];
    for v in &mut state.projects[0].tracks[0].versions {
        v.sha256 = Some("same".into());
    }
    let index = vec![
        entry("Tiefgang/Nachtbus/Versionen/v1 Take.wav", Kind::Version, "v1", 100, "same"),
        entry("Tiefgang/Nachtbus/Versionen/v2 Take.wav", Kind::Version, "v2", 100, "same"),
    ];
    let disk = vec![file("Tiefgang/Nachtbus/Versionen/v2 Keeper.wav", 100, OLD, Some("same"))];
    let actions = plan(&state, &index, &disk, NOW);
    assert!(actions.contains(&Action::Relabel {
        from: "Tiefgang/Nachtbus/Versionen/v2 Take.wav".into(),
        to: "Tiefgang/Nachtbus/Versionen/v2 Keeper.wav".into(),
        version_id: "v2".into(),
        label: Some("Keeper".into()),
    }), "{actions:?}");
    assert!(actions.contains(&Action::TrashRemote { path: "Tiefgang/Nachtbus/Versionen/v1 Take.wav".into(), kind: Kind::Version, remote_id: "v1".into() }));
}

#[test]
fn renamed_files_find_their_twin_in_their_own_track_only() {
    // Two tracks with the same files, deleted locally in the other one; its entries come first in the index
    let mut state = hub();
    let mut other = state.projects[0].tracks[0].clone();
    other.id = "t2".into();
    other.name = "Morgengrauen".into();
    other.versions[0].id = "v2".into();
    other.versions[0].sha256 = Some("hash-v1".into());
    other.stems[0].id = "s2".into();
    state.projects[0].tracks.push(other);
    let (mut index, mut disk) = synced();
    let v1_other = "Tiefgang/Morgengrauen/Versionen/v1 Rough Mix.wav";
    let drums_other = "Tiefgang/Morgengrauen/Stems/Drums.wav";
    index.insert(0, entry(v1_other, Kind::Version, "v2", 100, "hash-v1"));
    index.insert(1, entry(drums_other, Kind::Stem, "s2", 50, "drums-1"));
    disk[0] = file("Tiefgang/Nachtbus/Versionen/v1 Final.wav", 100, OLD, Some("hash-v1"));
    disk[1] = file("Tiefgang/Nachtbus/Stems/Drums (lokal).wav", 50, OLD, Some("drums-1"));
    let actions = plan(&state, &index, &disk, NOW);
    assert_eq!(
        actions,
        vec![
            Action::Download { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s1".into() },
            Action::Skip { path: "Tiefgang/Nachtbus/Stems/Drums (lokal).wav".into(), reason: SkipReason::LocalOnly },
            Action::Relabel { from: V1.into(), to: "Tiefgang/Nachtbus/Versionen/v1 Final.wav".into(), version_id: "v1".into(), label: Some("Final".into()) },
            Action::TrashRemote { path: drums_other.into(), kind: Kind::Stem, remote_id: "s2".into() },
            Action::TrashRemote { path: v1_other.into(), kind: Kind::Version, remote_id: "v2".into() },
        ]
    );
}

#[test]
fn a_renamed_version_file_not_yet_hashed_holds_both_names() {
    let (index, mut disk) = synced();
    disk[0] = file("Tiefgang/Nachtbus/Versionen/v1 Final.wav", 100, NOW - 1, None);
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![Action::Skip { path: "Tiefgang/Nachtbus/Versionen/v1 Final.wav".into(), reason: SkipReason::Busy }]
    );
}

#[test]
fn a_label_changed_in_the_hub_renames_the_local_file() {
    let (index, disk) = synced();
    let mut state = hub();
    state.projects[0].tracks[0].versions[0].label = Some("Final".into());
    assert_eq!(
        plan(&state, &index, &disk, NOW),
        vec![Action::MoveLocal { from: V1.into(), to: "Tiefgang/Nachtbus/Versionen/v1 Final.wav".into() }]
    );
}

#[test]
fn deleting_locally_moves_it_into_the_hubs_trash() {
    let (index, mut disk) = synced();
    disk.remove(1);
    assert_eq!(plan(&hub(), &index, &disk, NOW), vec![Action::TrashRemote { path: DRUMS.into(), kind: Kind::Stem, remote_id: "s1".into() }]);
}

#[test]
fn deleted_in_the_hub_goes_into_the_system_trash() {
    let (index, disk) = synced();
    let mut state = hub();
    state.projects[0].tracks[0].stems.clear();
    assert_eq!(plan(&state, &index, &disk, NOW), vec![Action::TrashLocal { path: DRUMS.into() }]);
}

#[test]
fn deleted_in_the_hub_but_changed_locally_goes_up_again() {
    let (index, mut disk) = synced();
    disk[1] = file(DRUMS, 45, OLD + 60, None);
    let mut state = hub();
    state.projects[0].tracks[0].stems.clear();
    assert_eq!(
        plan(&state, &index, &disk, NOW),
        vec![Action::UploadStem { dir: None, path: DRUMS.into(), track: TrackRef::Existing("t1".into()), name: "Drums".into() }]
    );
}

#[test]
fn an_unknown_file_where_the_hubs_file_belongs_moves_aside() {
    let disk = vec![file(DRUMS, 99, OLD, Some("other"))];
    let actions = plan(&hub(), &[], &disk, NOW);
    let aside = |to: &str| Action::KeepAside { path: DRUMS.into(), to: to.into(), kind: Kind::Stem, remote_id: "s1".into() };
    assert!(actions.contains(&aside("Tiefgang/Nachtbus/Stems/Drums (lokal).wav")));

    // Earlier copies stay
    let disk = vec![
        file(DRUMS, 99, OLD, Some("other")),
        file("Tiefgang/Nachtbus/Stems/Drums (lokal).wav", 1, OLD, None),
        file("Tiefgang/Nachtbus/Stems/Drums (lokal 2).wav", 1, OLD, None),
    ];
    let actions = plan(&hub(), &[], &disk, NOW);
    assert!(actions.contains(&aside("Tiefgang/Nachtbus/Stems/Drums (lokal 3).wav")));
}

#[test]
fn other_files_stay_local() {
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Nachtbus/Stems/.DS_Store", 1, OLD, None));
    disk.push(file("Tiefgang/Nachtbus/Nachtbus.als", 1, OLD, None));
    disk.push(file("loose.wav", 1, OLD, None));
    assert_eq!(
        plan(&hub(), &index, &disk, NOW),
        vec![
            Action::Skip { path: "Tiefgang/Nachtbus/Nachtbus.als".into(), reason: SkipReason::NotAudio },
            Action::Skip { path: "loose.wav".into(), reason: SkipReason::Unplaced },
        ]
    );
}

#[test]
fn projects_named_alike_are_reported_and_left_alone() {
    let mut state = hub();
    let mut twin = state.projects[0].clone();
    twin.id = "p2".into();
    twin.tracks[0].id = "t2".into();
    twin.tracks[0].versions[0].id = "v2".into();
    twin.tracks[0].stems[0].id = "s2".into();
    state.projects.push(twin);
    // Both synced the first project earlier; a new bounce lies in its folder
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", 120, OLD, Some("x")));
    disk.push(file("Demos 2026/Skizze/Stems/Bass.wav", 70, OLD, None));
    assert_eq!(
        plan(&state, &index, &disk, NOW),
        vec![
            Action::Skip { path: "Tiefgang".into(), reason: SkipReason::Collision },
            Action::UploadStem {
                dir: None,
                path: "Demos 2026/Skizze/Stems/Bass.wav".into(),
                track: TrackRef::New { project: ProjectRef::New("Demos 2026".into()), name: "Skizze".into() },
                name: "Bass".into()
            },
        ]
    );
}

#[test]
fn names_differing_only_in_case_collide_too() {
    let mut state = hub();
    let mut twin = state.projects[0].clone();
    twin.id = "p2".into();
    twin.name = "TIEFGANG".into();
    twin.tracks[0].id = "t2".into();
    twin.tracks[0].versions[0].id = "v2".into();
    twin.tracks[0].stems[0].id = "s2".into();
    state.projects.push(twin);
    let actions = plan(&state, &[], &[], NOW);
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert!(matches!(&actions[0], Action::Skip { path, reason: SkipReason::Collision } if path.eq_ignore_ascii_case("Tiefgang")));
}

#[test]
fn a_collision_born_from_a_rename_in_the_hub_leaves_the_synced_files_alone() {
    // Both synced as "Tiefgang"; then the hub renamed it "Demos", where another project of that name exists
    let (index, disk) = synced();
    let mut state = hub();
    state.projects[0].name = "Demos".into();
    let mut twin = state.projects[0].clone();
    twin.id = "p2".into();
    twin.tracks[0].id = "t2".into();
    twin.tracks[0].versions[0].id = "v2".into();
    twin.tracks[0].stems[0].id = "s2".into();
    state.projects.push(twin);
    assert_eq!(plan(&state, &index, &disk, NOW), vec![Action::Skip { path: "Demos".into(), reason: SkipReason::Collision }]);
}

#[test]
fn stems_named_alike_block_only_that_file() {
    let mut state = hub();
    state.projects[0].tracks[0].stems.push(stem("s2", "Drums", 60, "drums-2"));
    let (index, disk) = synced();
    assert_eq!(plan(&state, &index, &disk, NOW), vec![Action::Skip { path: DRUMS.into(), reason: SkipReason::Collision }]);
    assert_eq!(plan(&state, &[], &[], NOW), vec![
        Action::Skip { path: DRUMS.into(), reason: SkipReason::Collision },
        Action::Download { path: V1.into(), kind: Kind::Version, remote_id: "v1".into() },
    ]);
}

#[test]
fn without_upload_rights_new_files_stay_local() {
    let (index, mut disk) = synced();
    let mut state = hub();
    state.projects[0].can_upload = false;
    disk.push(file("Tiefgang/Nachtbus/Stems/Bass.wav", 70, OLD, None));
    assert_eq!(
        plan(&state, &index, &disk, NOW),
        vec![Action::Skip { path: "Tiefgang/Nachtbus/Stems/Bass.wav".into(), reason: SkipReason::NoUploadRights }]
    );
}

#[test]
fn regression_ambiguous_case_variants_never_replace_a_synced_file() {
    let (index, mut disk) = synced();
    disk.push(file("Tiefgang/Nachtbus/Stems/DRUMS.wav", 40, OLD, Some("other")));
    assert!(matches!(plan(&hub(), &index, &disk, NOW).as_slice(), [Action::Skip { reason: SkipReason::Collision, .. }]));
}

#[test]
fn regression_unhashed_local_copies_never_trash_the_originals() {
    let (index, mut disk) = synced();
    for d in &mut disk {
        d.path = d.path.replace(".wav", " (lokal).wav");
        d.modified = NOW - 1;
    }
    for (now, expected) in [(NOW, SkipReason::Busy), (NOW + 60, SkipReason::Unreadable)] {
        let actions = plan(&hub(), &index, &disk, now);
        assert_eq!(actions.len(), 2, "{actions:?}");
        assert!(actions.iter().all(|a| matches!(a, Action::Skip { reason, .. } if *reason == expected)));
    }
}

#[test]
fn regression_ambiguous_folders_block_deletions_and_new_downloads() {
    let (index, mut disk) = synced();
    disk.pop();
    disk.push(file("Tiefgang/Nachtbus/Stems/one.txt", 1, OLD, None));
    disk.push(file("Tiefgang/Nachtbus/stems/two.txt", 1, OLD, None));
    let mut state = hub();
    state.projects[0].tracks[0].stems.push(stem("s2", "Bass", 42, "bass"));
    assert!(matches!(plan(&state, &index, &disk, NOW).as_slice(), [Action::Skip { reason: SkipReason::Collision, .. }]));
}

#[test]
fn regression_colliding_local_copies_cannot_hide_a_pending_rename() {
    let (index, mut disk) = synced();
    disk.pop();
    for name in ["Drums", "DRUMS"] {
        disk.push(file(&format!("Tiefgang/Nachtbus/Stems/{name} (lokal).wav"), 50, NOW, None));
    }
    assert!(matches!(plan(&hub(), &index, &disk, NOW).as_slice(), [Action::Skip { reason: SkipReason::Collision, .. }]));
}

#[test]
fn mixes_and_explicit_folders_take_priority_over_stem_hints() {
    let bounce = file("Band/Piano/piano.wav", 70, OLD, None);
    assert!(matches!(plan(&State::default(), &[], &[bounce], NOW).as_slice(), [Action::UploadVersion { .. }]));
    for name in ["Spur der Steine.wav", "Stem the Tide.wav", "Final Mix.wav", "Bass Master.wav", "Drums Bounce.wav", "v2 Bass.wav", "Versionen/Kick#01.wav", "My Song.wav"] {
        let d = file(&format!("Band/Song/{name}"), 70, OLD, None);
        assert!(matches!(plan(&State::default(), &[], &[d], NOW).as_slice(), [Action::UploadVersion { .. }]), "{name}");
    }
    for name in ["Stems/Mix.wav", "01 Kick.wav", "Gesang.wav", "Gitarre#03.wav", "Audio 1#01.1.wav", "Hi-Hat.wav", "Lead Vocals.wav", "Spur 2.wav"] {
        let d = file(&format!("Band/Song/{name}"), 70, OLD, None);
        assert!(matches!(plan(&State::default(), &[], &[d], NOW).as_slice(), [Action::UploadStem { .. }]), "{name}");
    }
}

#[test]
fn regression_a_stem_waiting_for_download_keeps_its_name() {
    let d = file("Tiefgang/Nachtbus/drums.wav", 70, OLD, None);
    let actions = plan(&hub(), &[], &[d], NOW);
    assert!(actions.contains(&Action::Skip { path: "Tiefgang/Nachtbus/drums.wav".into(), reason: SkipReason::Collision }));
    assert!(!actions.iter().any(|a| matches!(a, Action::UploadStem { .. })));
}
