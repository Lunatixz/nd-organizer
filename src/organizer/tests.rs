    use super::*;
    use crate::config::Config;
    use std::fs;

    fn tags(genre: &str, title: &str, album: &str) -> crate::tags::TrackTags {
        crate::tags::TrackTags {
            genre: genre.into(),
            title: title.into(),
            album: album.into(),
            ..Default::default()
        }
    }

    #[test]
    fn holiday_and_classical_classification() {
        // Genre-driven (authoritative).
        assert!(is_holiday(&tags("Christmas Music", "Rudolph", "")));
        assert!(is_holiday(&tags("Holiday", "Sleigh Ride", "")));
        assert!(is_classical(&tags("Classical", "Symphony No. 5", "")));
        assert!(is_classical(&tags("Opera", "Nessun Dorma", "")));
        assert!(is_classical(&tags("Baroque", "Brandenburg Concerto", "")));
        // Title/album-driven — the untagged inbox holiday corpus.
        assert!(is_holiday(&tags("", "Last Christmas", "")));
        assert!(is_holiday(&tags("", "Feliz Navidad", "")));
        assert!(is_holiday(&tags("", "Insight", "Happy Holiday")));
        assert!(is_holiday(&tags("", "O Come All Ye Faithful", "")));
        assert!(is_holiday(&tags("", "Auld Lang Syne", "New Year's Eve")));
        // Precision: bare "holiday" in a title is NOT enough (Green Day,
        // Madonna); Santana must not match "santa"; rock never reads as
        // classical from its title alone.
        assert!(!is_holiday(&tags("Rock", "Holiday", "Road")));
        assert!(!is_holiday(&tags("Latin", "Smooth", "Santana")));
        // ...but "christmas" in the title is enough even without genre.
        assert!(is_holiday(&tags("Rock", "Christmas Eve", "")));
        assert!(!is_classical(&tags("Rock", "Bohemian Rhapsody", "")));
        assert!(!is_classical(&tags("", "Symphony of Destruction", "")));
        assert!(!is_classical(&tags("", "Prelude in C", "")));
        // Expanded holiday detection + apostrophe normalization + artist check.
        assert!(is_holiday(&tags("", "It\u{2019}s Beginning to Look a Lot Like Christmas", "")));
        assert!(is_holiday(&tags("", "Carol of the Bells", "")));
        assert!(is_holiday(&tags("", "Mele Kalikimaka", "")));
        assert!(is_holiday(&tags("Seasonal", "Winter Song", "")));
        assert!(is_holiday(&tags("", "Grandma", "Reindeer Games")));
        assert!(is_holiday(&crate::tags::TrackTags {
            artist: "The Christmas Choir".into(),
            ..Default::default()
        }));
        // Precision guards stay intact.
        assert!(!is_holiday(&tags("Rock", "Supersonic", "Noel Gallagher")));
        assert!(!is_holiday(&tags("Pop", "Holiday", "Madonna")));
    }

    #[test]
    fn relabel_plan_repoints_moves_and_target() {
        let mut plan = GroupPlan {
            bucket: Bucket::Singles,
            target_dir: "Old Artist/Singles/Old".into(),
            moves: vec![
                FileMove {
                    from: "a/1.mp3".into(),
                    to: "Old Artist/Singles/Old/01 - One.mp3".into(),
                    sidecars: vec!["cover.jpg".into()],
                },
                FileMove {
                    from: "a/2.mp3".into(),
                    to: "Old Artist/Singles/Old/02 - Two.mp3".into(),
                    sidecars: vec![],
                },
            ],
            ..Default::default()
        };
        relabel_plan(&mut plan, "New Artist/Singles/New");
        assert_eq!(plan.target_dir, "New Artist/Singles/New");
        assert_eq!(plan.moves[0].to, "New Artist/Singles/New/01 - One.mp3");
        assert_eq!(plan.moves[1].to, "New Artist/Singles/New/02 - Two.mp3");
        assert_eq!(plan.moves[0].from, "a/1.mp3");
        assert_eq!(plan.moves[0].sidecars, vec!["cover.jpg".to_string()]);
        // Same dir: no-op, no panic.
        relabel_plan(&mut plan, "New Artist/Singles/New");
        assert_eq!(plan.moves[0].to, "New Artist/Singles/New/01 - One.mp3");
    }

    #[test]
    fn collapse_album_artist_rules() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // VA marker + all tracks one real artist -> collapse.
        assert_eq!(
            collapse_album_artist("Various Artists", &t(&["Same Artist", "same artist"])),
            Some("Same Artist".into())
        );
        // Unknown + single resolved artist -> collapse.
        assert_eq!(
            collapse_album_artist("Unknown Artist", &t(&["Real"])),
            Some("Real".into())
        );
        // Missing album artist + one artist -> collapse.
        assert_eq!(
            collapse_album_artist("", &t(&["Real"])),
            Some("Real".into())
        );
        // True compilation (mixed artists) keeps the VA folder.
        assert_eq!(
            collapse_album_artist("Various Artists", &t(&["A", "B"])),
            None
        );
        // A still-placeholder track blocks the collapse.
        assert_eq!(
            collapse_album_artist("Various Artists", &t(&["Real", "Unknown Artist"])),
            None
        );
        // A real album artist is never touched.
        assert_eq!(collapse_album_artist("Real Artist", &t(&["Real Artist"])), None);
        // No track artists at all -> no guess.
        assert_eq!(collapse_album_artist("Various Artists", &t(&[])), None);
        // Other VA markers count too.
        assert_eq!(collapse_album_artist("Verschiedene Interpreten", &t(&["Real"])), Some("Real".into()));
    }

    /// Create a small library fixture on disk (tagless files, so classification
    /// uses folder/file-name fallbacks). Unique temp dir per call so parallel
    /// tests don't race.
    fn fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nd-organizer-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (album, files) in [
            (
                "Artist A/Album One",
                &["01 - Dream On.flac", "02 - Walk This Way.mp3"] as &[&str],
            ),
            ("Various Artists/Greatest Hits", &["01 - Hit One.flac"]),
            (
                "OST Sample/Original Soundtrack",
                &[
                    "01 - Theme.flac",
                    "02 - Credits.flac",
                    "03 - End.flac",
                ],
            ),
            ("Lone Singer/Single Song", &["01 - Only One.flac"]),
        ] {
            for f in files {
                let p = dir.join(album).join(f);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, b"not really audio").unwrap();
            }
        }
        dir
    }

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn discovers_all_albums() {
        let root = fixture("discover");
        let albums = discover_albums(&root);
        assert_eq!(albums.len(), 4, "expected 4 album dirs: {albums:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_pure_rules() {
        let c = cfg();
        let info = |album: &str, artist: &str, genre: &str, tracks: usize, multi: bool| AlbumInfo {
            album: album.into(),
            album_artist: artist.into(),
            year: None,
            genre: genre.into(),
            track_count: tracks,
            distinct_artists: if multi {
                vec!["A".into(), "B".into()]
            } else {
                vec![]
            },
            recording: Recording::Studio,
            release_type: String::new(),
            description: String::new(),
            compilation: false,
            release_type_from_tag: String::new(),
            disambiguation: String::new(),
        };

        assert_eq!(
            classify(&info("OST", "X", "Soundtrack", 12, false), &c),
            Bucket::Soundtrack
        );
        assert_eq!(
            classify(&info("Album", "X", "OST", 12, false), &c),
            Bucket::Soundtrack
        );
        // "ost" matches whole genre tokens only — Post-* genres are not soundtracks.
        assert_eq!(
            classify(&info("Astronaut", "Duran Duran", "Pop; Rock; Post-Rock", 12, false), &c),
            Bucket::Normal
        );
        assert_eq!(
            classify(&info("Unknown Pleasures", "Joy Division", "Post-Punk", 10, false), &c),
            Bucket::Normal
        );
        assert_eq!(
            classify(&info("Greatest", "Various Artists", "", 20, false), &c),
            Bucket::Various
        );
        assert_eq!(
            classify(&info("Comp", "Various", "Rock", 14, false), &c),
            Bucket::Various
        );
        assert_eq!(
            classify(&info("Multi", "", "Rock", 10, true), &c),
            Bucket::Various
        );
        // Below the track threshold -> singles, even with a real artist.
        assert_eq!(
            classify(&info("Solo", "X", "Rock", 1, false), &c),
            Bucket::Singles
        );
        // A compilation flag alone never overrides a real album artist.
        let mut comp = info("Hits", "X", "Rock", 10, false);
        comp.compilation = true;
        assert_eq!(classify(&comp, &c), Bucket::Normal);
        // Genuine multi-artist soundtracks still nest under VA.
        assert_eq!(
            classify(&info("OST", "Various Artists", "Soundtrack", 10, false), &c),
            Bucket::Soundtrack
        );
        // MusicBrainz release type drives classification when classifyFromMB is on.
        let mut c2 = cfg();
        c2.classify_from_mb = true;
        let mb_info = |t: &str| AlbumInfo {
            album: "Whatever".into(),
            album_artist: "X".into(),
            year: None,
            genre: String::new(),
            track_count: 14,
            distinct_artists: vec![],
            recording: Recording::Studio,
            release_type: t.to_string(),
            description: String::new(),
            compilation: false,
            release_type_from_tag: String::new(),
            disambiguation: String::new(),
        };
        assert_eq!(classify(&mb_info("Soundtrack"), &c2), Bucket::Soundtrack);
        // MB types greatest-hits releases "Compilation" but credits the
        // primary artist - that artist keeps the album.
        assert_eq!(classify(&mb_info("Compilation"), &c2), Bucket::Normal);
        assert_eq!(classify(&mb_info("Single"), &c2), Bucket::Singles);
        assert_eq!(classify(&mb_info("Album"), &c2), Bucket::Normal);
        assert_eq!(
            classify(&info("Partial", "X", "Rock", 2, false), &c),
            Bucket::Singles
        );
        assert_eq!(
            classify(&info("Real", "X", "Rock", 12, false), &c),
            Bucket::Normal
        );
        // Incomplete-album threshold is configurable.
        let mut c2 = cfg();
        c2.incomplete_album_min_tracks = 5;
        assert_eq!(
            classify(&info("Partial", "X", "Rock", 4, false), &c2),
            Bucket::Singles
        );
        // Singles routing can be turned off entirely: singles/incomplete albums
        // stay as normal albums in their own folder.
        let mut c3 = cfg();
        c3.singles_enabled = false;
        assert_eq!(
            classify(&info("Solo", "X", "Rock", 1, false), &c3),
            Bucket::Normal
        );
        assert_eq!(
            classify(&info("Partial", "X", "Rock", 2, false), &c3),
            Bucket::Normal
        );
    }

    #[test]
    fn album_info_falls_back_to_folder_names() {
        let root = fixture("info");
        let albums = discover_albums(&root);
        let one = albums
            .iter()
            .find(|a| a.dir.ends_with("Album One"))
            .unwrap();
        let info = album_info(one);
        assert_eq!(info.album, "Album One"); // folder name fallback
        assert_eq!(info.track_count, 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_builds_for_tagless_fixture() {
        let root = fixture("plan");
        let albums = discover_albums(&root);
        let c = cfg();
        for a in &albums {
            let p = build_plan(a, &c, &root);
            assert!(!p.target_dir.is_empty(), "target empty for {:?}", a.dir);
            if p.bucket == Bucket::Soundtrack {
                // Soundtracks nest under the various-artist root by default.
                let expect = format!("{}/{}", c.various_folder, c.soundtrack_folder);
                assert!(p.target_dir.starts_with(&expect), "{:?}", p.target_dir);
            } else {
                // Tagless albums have no artist, so singles fall back to
                // Unknown Artist - never the various-artist folder.
                assert_eq!(p.bucket, Bucket::Singles);
                assert!(
                    p.target_dir.starts_with("Unknown Artist/Singles"),
                    "{:?}",
                    p.target_dir
                );
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn singles_land_under_artist_when_known() {
        let mut c = cfg();
        let info = AlbumInfo {
            album: "Crazy".into(),
            album_artist: "Beyonce".into(),
            year: None,
            genre: String::new(),
            track_count: 1,
            distinct_artists: vec![],
            recording: Recording::Studio,
            release_type: String::new(),
            description: String::new(),
            compilation: false,
            release_type_from_tag: String::new(),
            disambiguation: String::new(),
        };
        assert_eq!(
            target_album_dir(Bucket::Singles, &info, &c, "Crazy"),
            "Beyonce/Singles"
        );
        // Unknown artist: singles are never filed under Various Artists.
        let mut anon = info.clone();
        anon.album_artist = String::new();
        assert_eq!(
            target_album_dir(Bucket::Singles, &anon, &c, "Crazy"),
            "Unknown Artist/Singles"
        );
        // Live single: flat Singles dir, no per-recording folder.
        let mut live = info.clone();
        live.recording = Recording::Live;
        assert_eq!(
            target_album_dir(Bucket::Singles, &live, &c, "Crazy"),
            "Beyonce/Singles"
        );
        // Opting out restores the flat various-artist layout.
        c.singles_under_artist = false;
        assert_eq!(
            target_album_dir(Bucket::Singles, &info, &c, "Crazy"),
            "Various Artists/Singles/Beyonce"
        );
    }

    #[test]
    fn soundtrack_nesting_respects_config() {
        let root = fixture("nested");
        let albums = discover_albums(&root);
        let soundtrack = albums
            .iter()
            .find(|a| a.dir.contains("Soundtrack"))
            .unwrap();
        let mut c = cfg();
        assert!(target_album_dir(
            Bucket::Soundtrack,
            &album_info_with_nfo(soundtrack, &c, &root),
            &c,
            "Theme"
        )
        .starts_with(&format!("{}/{}", c.various_folder, c.soundtrack_folder)));
        c.nest_buckets_under_various = false;
        assert!(target_album_dir(
            Bucket::Soundtrack,
            &album_info_with_nfo(soundtrack, &c, &root),
            &c,
            "Theme"
        )
        .starts_with(&c.soundtrack_folder));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_respects_excludes() {
        let root = fixture("excl");
        let albums = discover_albums_skip(
            &root,
            true,
            &["Artist A".to_string(), "OST Sample/*".to_string()],
            0,
            0,
        );
        assert_eq!(albums.len(), 2, "expected 2 remaining albums: {albums:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nfo_fills_missing_fields() {
        let root = std::env::temp_dir().join(format!("nd-organizer-nfo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist Folder")).unwrap();
        fs::write(root.join("Artist Folder/01 - Track.flac"), b"x").unwrap();
        fs::write(
            root.join("Artist Folder/album.nfo"),
            r#"<album><title>Great Album</title><albumartist>Real Artist</albumartist><year>1987</year><genre>Synthpop</genre></album>"#,
        )
        .unwrap();

        let albums = discover_albums(&root);
        assert_eq!(albums.len(), 1);
        let nfo = nfo::read_album_nfo(&root.join("Artist Folder"));
        assert!(nfo.is_some(), "read_album_nfo returned None");
        let info = album_info_with_nfo(&albums[0], &Config::default(), &root);
        assert_eq!(info.album, "Great Album");
        assert_eq!(info.album_artist, "Real Artist");
        assert_eq!(info.year, Some(1987));
        assert_eq!(info.genre, "Synthpop");

        // With no tags/nfo the folder name is the only fallback.
        let info_no_nfo = album_info(&albums[0]);
        assert_eq!(info_no_nfo.album, "Artist Folder");
        assert!(info_no_nfo.album_artist.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_moves_files_and_cleans_source() {
        let root = fixture("apply");
        let albums = discover_albums(&root);
        let c = cfg();
        let mut any_move = false;
        for a in &albums {
            let plan = build_plan(a, &c, &root);
            if !plan.moves.is_empty() {
                any_move = true;
                apply_plan(&root, &plan, true).unwrap();
            }
        }
        assert!(any_move, "fixture should produce at least one move");
        // Old album dirs must be pruned after their content moved out.
        assert!(!root.join("Artist A/Album One").exists());
        assert!(!root.join("Various Artists/Greatest Hits").exists());
        assert!(!root.join("Lone Singer/Single Song").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn render_sidecar_moves_only_matching_stem() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-sidecar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        fs::write(root.join("Album/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Album/01 - Song.lrc"), b"x").unwrap();
        fs::write(root.join("Album/album.nfo"), b"<album/>").unwrap();
        fs::write(root.join("Album/cover.jpg"), b"x").unwrap();
        let albums = discover_albums(&root);
        assert_eq!(albums.len(), 1);
        let plan = build_plan(&albums[0], &Config::default(), &root);
        assert_eq!(plan.moves.len(), 1);
        // Track-scoped sidecar follows its stem.
        assert_eq!(plan.moves[0].sidecars, vec!["01 - Song.lrc"]);
        // Album-level sidecars move with the folder.
        assert!(plan.dir_sidecars.contains(&"album.nfo".to_string()));
        assert!(plan.dir_sidecars.contains(&"cover.jpg".to_string()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_moves_dir_sidecars() {
        let root = std::env::temp_dir().join(format!("nd-organizer-dirsc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Some Artist/Some Album")).unwrap();
        fs::write(root.join("Some Artist/Some Album/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Some Artist/Some Album/album.nfo"), b"<album/>").unwrap();
        let albums = discover_albums(&root);
        let plan = build_plan(&albums[0], &Config::default(), &root);
        assert!(plan.dir_sidecars.contains(&"album.nfo".to_string()));
        apply_plan(&root, &plan, true).unwrap();
        // The nfo moved with the album and the source dir is gone.
        let target = root.join(&plan.target_dir);
        assert!(target.join("album.nfo").exists());
        assert!(!root.join("Some Artist/Some Album/album.nfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_carries_leftover_sidecars_to_new_folder() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lostsc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Old Dir")).unwrap();
        fs::write(root.join("Old Dir/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Old Dir/folder.jpg"), b"j").unwrap();
        fs::write(root.join("Old Dir/album.sfv"), b"h").unwrap();
        fs::write(root.join("Old Dir/cd.png"), b"p").unwrap();
        let tags = TrackTags {
            album: "New Album".into(),
            album_artist: "Artist".into(),
            title: "Song".into(),
            track: Some(1),
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> =
            vec![("Old Dir/01 - Song.flac".into(), tags)];
        let plan = build_group_plan(&root, &Config::default(), &files, "Old Dir", "", None, "", None);
        assert_ne!(plan.target_dir, "Old Dir");
        apply_group_plan(&root, &plan, &Config::default()).unwrap();
        let target = root.join(&plan.target_dir);
        // Default file schema is "{albumArtist} {album} {track:02} - {title}".
        assert!(target.join("Artist New Album 01 - Song.flac").exists());
        assert!(target.join("folder.jpg").exists());
        assert!(target.join("album.sfv").exists());
        assert!(target.join("cd.png").exists());
        assert!(!root.join("Old Dir").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_sidecar_twin_moves_into_audio_sibling() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-merge-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist/Good Album (2011)")).unwrap();
        fs::write(root.join("Artist/Good Album (2011)/01.flac"), b"x").unwrap();
        fs::write(root.join("Artist/Good Album (2011)/folder.jpg"), b"j").unwrap();
        fs::create_dir_all(root.join("Artist/Good Album (2011) Deluxe")).unwrap();
        fs::write(root.join("Artist/Good Album (2011) Deluxe/cd.png"), b"p").unwrap();
        fs::write(root.join("Artist/Good Album (2011) Deluxe/album.nfo"), b"<a/>").unwrap();
        fs::write(root.join("Artist/Good Album (2011) Deluxe/folder.jpg"), b"j2").unwrap();

        let orphan = root.join("Artist/Good Album (2011) Deluxe");
        let (n, dest) = merge_sidecar_twin(&orphan, false).expect("should merge");
        assert_eq!(n, 3);
        assert_eq!(dest, root.join("Artist/Good Album (2011)"));
        let album = root.join("Artist/Good Album (2011)");
        assert!(album.join("cd.png").exists());
        assert!(album.join("album.nfo").exists());
        assert!(album.join("folder.jpg").exists());
        assert!(!orphan.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_sidecar_twin_unrelated_names_left_alone() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-merge2-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist/Alpha (2000)")).unwrap();
        fs::write(root.join("Artist/Alpha (2000)/a.flac"), b"x").unwrap();
        fs::create_dir_all(root.join("Artist/Totally Different")).unwrap();
        fs::write(root.join("Artist/Totally Different/cover.jpg"), b"c").unwrap();

        assert!(merge_sidecar_twin(&root.join("Artist/Totally Different"), false).is_none());
        assert!(root.join("Artist/Totally Different/cover.jpg").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_walk_merges_twins_across_the_whole_tree() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-walk-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for (artist, album) in [
            ("A Artist", "Album (2000)"),
            ("M Artist", "Plain (1999)"),
            ("Z Artist", "Album (2011)"),
        ] {
            fs::create_dir_all(root.join(format!("{artist}/{album}"))).unwrap();
            fs::write(root.join(format!("{artist}/{album}/01.flac")), b"x").unwrap();
        }
        for twin in [
            "A Artist/Album (2000) Deluxe",
            "Z Artist/Album (2011) Deluxe",
        ] {
            fs::create_dir_all(root.join(twin)).unwrap();
            fs::write(root.join(twin).join("album.nfo"), b"<a/>").unwrap();
        }

        let mut stack = vec![(String::new(), false)];
        let (lines, merged, deleted, done) =
            cleanup_walk(&root, &mut stack, false, false, false, &[], std::time::Duration::from_secs(60));
        assert!(done);
        assert_eq!(merged, 2, "both twins merged: {lines:?}");
        assert_eq!(deleted, 0);
        assert!(root.join("A Artist/Album (2000)/album.nfo").exists());
        assert!(root.join("Z Artist/Album (2011)/album.nfo").exists());
        assert!(root.join("A Artist/Album (2000)/01.flac").exists());
        assert!(!root.join("A Artist/Album (2000) Deluxe").exists());
        assert!(!root.join("Z Artist/Album (2011) Deluxe").exists());
        assert!(root.join("M Artist/Plain (1999)/01.flac").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_walk_wipes_leaf_junk_folders_but_never_touches_audio_trees() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-wipe-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        // Leaf junk: audio moved away, stale sidecar left behind.
        fs::create_dir_all(root.join("Artist/Old Album (1990)")).unwrap();
        fs::write(root.join("Artist/Old Album (1990)/cover.jpg"), b"c").unwrap();
        // Truly empty folder.
        fs::create_dir_all(root.join("Artist/Empty Band")).unwrap();
        // Live album: must survive.
        fs::create_dir_all(root.join("Artist/Kept (2000)")).unwrap();
        fs::write(root.join("Artist/Kept (2000)/01.flac"), b"x").unwrap();
        // No direct audio but an audio-bearing subdir: the wipe must bail —
        // wiping here would destroy the subtree (this is the inbox/2 case).
        fs::create_dir_all(root.join("Artist/Parent Junk/Kid (1995)")).unwrap();
        fs::write(root.join("Artist/Parent Junk/artist.nfo"), b"<a/>").unwrap();
        fs::write(root.join("Artist/Parent Junk/Kid (1995)/02.flac"), b"x").unwrap();
        // Hidden file + skip_hidden: folder stays.
        fs::create_dir_all(root.join("Artist/Hidden Junk")).unwrap();
        fs::write(root.join("Artist/Hidden Junk/.keep"), b"k").unwrap();

        let mut stack = vec![(String::new(), false)];
        let (lines, merged, deleted, done) = cleanup_walk(
            &root,
            &mut stack,
            false,
            true,
            true,
            &[],
            std::time::Duration::from_secs(60),
        );
        assert!(done, "{lines:?}");
        assert_eq!(merged, 0, "{lines:?}");
        assert_eq!(deleted, 2, "leaf junk + empty folder: {lines:?}");
        assert!(!root.join("Artist/Old Album (1990)").exists(), "leaf junk wiped");
        assert!(!root.join("Artist/Empty Band").exists(), "empty wiped");
        assert!(root.join("Artist/Kept (2000)/01.flac").exists());
        assert!(
            root.join("Artist/Parent Junk/artist.nfo").exists()
                && root.join("Artist/Parent Junk/Kid (1995)/02.flac").exists(),
            "dirs with subdirs are never wiped: {lines:?}"
        );
        assert!(root.join("Artist/Hidden Junk/.keep").exists(), "skip_hidden keeps it");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn force_unknown_artist_gate() {
        use crate::config::Config;
        use crate::tags::TrackTags;
        let mut cfg = Config {
            force_refingerprint_unknown_artist: true,
            ..Default::default()
        };
        // Unparseable entry counts as placeholder (same as recompute).
        assert!(force_unknown_artist(&cfg, None));
        // Placeholder artist + no mbid -> kept in the verify list.
        let ph = TrackTags {
            artist: "Unknown Artist".into(),
            ..Default::default()
        };
        assert!(force_unknown_artist(&cfg, Some(&ph)));
        // "Unless MB says it is": any mbid exempts the track.
        let mut with_mbid = ph.clone();
        with_mbid.mbid_recording = "rec-id".into();
        assert!(!force_unknown_artist(&cfg, Some(&with_mbid)));
        // Resolved artist on both fields -> never forced (an empty album_artist
        // counts as placeholder — production OR semantics, unchanged here).
        let real = TrackTags {
            artist: "Massive Attack".into(),
            album_artist: "Massive Attack".into(),
            ..Default::default()
        };
        assert!(!force_unknown_artist(&cfg, Some(&real)));
        // Gate off -> never forced.
        cfg.force_refingerprint_unknown_artist = false;
        assert!(!force_unknown_artist(&cfg, None));
    }

    #[test]
    fn cleanup_walk_resumes_across_slices_without_truncating() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-walkr-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for twin in ["Artist/Album (2001) Deluxe", "Later Artist/Album (2002) Deluxe"] {
            let dir = root.join(twin);
            fs::create_dir_all(dir.parent().unwrap()).unwrap();
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cover.jpg"), b"c").unwrap();
            let album = twin.replace(" Deluxe", "");
            fs::create_dir_all(root.join(&album)).unwrap();
            fs::write(root.join(&album).join("01.flac"), b"x").unwrap();
        }

        // Budget zero: exactly one stack step per call — the walk only
        // finishes if the cursor genuinely resumes (the old up-front
        // collect had no cursor and silently dropped everything past
        // its time budget).
        let mut stack = vec![(String::new(), false)];
        let mut merged = 0usize;
        let mut calls = 0usize;
        loop {
            calls += 1;
            assert!(calls < 200, "walk must terminate");
            let (_, m, _, done) = cleanup_walk(
                &root,
                &mut stack,
                false,
                false,
                false,
                &[],
                std::time::Duration::ZERO,
            );
            merged += m;
            if done {
                break;
            }
        }
        assert!(calls > 4, "zero budget must slice the walk: {calls} calls");
        assert_eq!(merged, 2, "every slice's merges count, none lost");
        assert!(!root.join("Artist/Album (2001) Deluxe").exists());
        assert!(!root.join("Later Artist/Album (2002) Deluxe").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn norm_name_unifies_quotes_and_strips_groups() {
        assert_eq!(
            norm_name("Don’t Forget Your Roots (2011)"),
            norm_name("Don't Forget Your Roots")
        );
        assert_eq!(
            norm_name("The Secret of Us (Deluxe) (2024)"),
            norm_name("The Secret of Us")
        );
        assert!(prefix_score("Rumours (1977)", "Rumours") >= 4);
        assert_eq!(prefix_score("Alpha", "Totally Different"), 0);
    }

    #[test]
    fn prune_can_be_disabled() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-noprune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Some Artist/Some Album")).unwrap();
        fs::write(root.join("Some Artist/Some Album/01 - Song.flac"), b"x").unwrap();
        let albums = discover_albums(&root);
        let plan = build_plan(&albums[0], &Config::default(), &root);
        assert!(!plan.moves.is_empty());
        apply_plan(&root, &plan, false).unwrap();
        // Files moved but the now-empty source folder is left in place.
        assert!(root
            .join(&plan.target_dir)
            .join(plan.moves[0].to.rsplit('/').next().unwrap())
            .exists());
        assert!(root.join("Some Artist/Some Album").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn filename_tags_parse_common_patterns() {
        let a = tags_from_filename("01 - Pink Floyd - Breathe.flac");
        assert_eq!(a.track, Some(1));
        assert_eq!(a.artist, "Pink Floyd");
        assert_eq!(a.title, "Breathe");
        let b = tags_from_filename("03 - Song Title.mp3");
        assert_eq!(b.track, Some(3));
        assert_eq!(b.title, "Song Title");
        assert!(b.artist.is_empty());
        let c = tags_from_filename("Artist - Track.flac");
        assert!(c.track.is_none());
        assert_eq!(c.artist, "Artist");
        assert_eq!(c.title, "Track");
        let d = tags_from_filename("JustATitle.ogg");
        assert_eq!(d.title, "JustATitle");
    }

    #[test]
    fn group_plan_year_falls_back_to_mb_date_and_strips_empty_parens() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-year-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        for n in ["01 - Song.flac", "02 - Song.flac", "03 - Song.flac"] {
            fs::write(root.join("Album").join(n), b"x").unwrap();
        }
        let t = |year: Option<u32>, track: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(track),
            year,
            ..Default::default()
        };
        // 3 files with distinct track numbers (so they are not duplicates):
        // a full album, so the (year) folder rendering under test is
        // exercised (smaller groups would classify as Singles).
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Album/{n} - Song.flac"), t(None, i as u32 + 1)))
            .collect();
        // Missing tag year -> MB release date fills it: "(1991)".
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files,
            "Album",
            "",
            Some("1991-09-12"),
            "",
            None,
        );
        assert!(plan.target_dir.ends_with("Album (1991)"), "{}", plan.target_dir);
        // No tag year and no MB date -> empty parens are stripped.
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert!(plan.target_dir.ends_with("Album"), "{}", plan.target_dir);
        assert!(!plan.target_dir.contains("()"), "{}", plan.target_dir);
        // Year 0 in tags is invalid -> MB date wins.
        let files0: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Album/{n} - Song.flac"), t(Some(0), i as u32 + 1)))
            .collect();
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files0,
            "Album",
            "",
            Some("2003"),
            "",
            None,
        );
        assert!(plan.target_dir.ends_with("Album (2003)"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_year_falls_back_to_existing_nfo() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-nfoyear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Renegades")).unwrap();
        // The NFO an earlier enrich pass wrote carries the year the tags lack.
        fs::write(
            root.join("Renegades/album.nfo"),
            "<?xml version=\"1.0\"?><album><title>Renegades</title><year>2000</year></album>",
        )
        .unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Rage Against the Machine".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert!(plan.target_dir.contains("(2000)"), "{}", plan.target_dir);
        // read_nfo off -> NFO ignored, no year.
        let cfg = Config {
            read_nfo: false,
            ..Default::default()
        };
        let plan = build_group_plan(&root, &cfg, &files, "Renegades", "", None, "", None);
        assert!(!plan.target_dir.contains("(2000)"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_year_falls_back_to_nfo_releasedate() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-ndreleasedate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Renegades")).unwrap();
        // Real-world NFOs often only carry <releasedate>, never <year>.
        fs::write(
            root.join("Renegades/album.nfo"),
            "<?xml version=\"1.0\"?><album><title>Renegades</title><releasedate>11/28/2000</releasedate></album>",
        )
        .unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Rage Against the Machine".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert!(plan.target_dir.contains("(2000)"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_adopts_existing_year_sibling() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-adoptyear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Yearless twin + year'd twin beside it, no year source anywhere:
        // the yearless group must plan into the year'd folder, not stay put.
        fs::create_dir_all(root.join("Artist/Renegades")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (2000)")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Artist/Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert_eq!(plan.target_dir, "Artist/Renegades (2000)");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_yeared_group_not_drained_to_yearless_sibling() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-nodrain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Year'd current dir + no year source: rendered target is yearless and
        // exists - the plan must stay in the year'd folder, not drain into it.
        fs::create_dir_all(root.join("Artist/Renegades")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (2000)")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| {
                (
                    format!("Artist/Renegades (2000)/{n} - Song.flac"),
                    t(i as u32 + 1),
                )
            })
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert_eq!(plan.target_dir, "Artist/Renegades (2000)");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_ambiguous_year_siblings_not_adopted() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-ambigyear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Two year'd variants: ambiguous, leave the rendered target alone.
        fs::create_dir_all(root.join("Artist/Renegades")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (1999)")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (2000)")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Artist/Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert_eq!(plan.target_dir, "Artist/Renegades");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_disambiguation_renders_and_strips_empty() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-disamb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(n),
            year: Some(2026),
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Album/{n} - Song.flac"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(
            &root, &Config::default(), &files, "Album", "", None, "deluxe edition",
            None,
        );
        assert!(plan.target_dir.contains("(deluxe edition)"), "{}", plan.target_dir);
        // No disambiguation -> the " ()" group is stripped.
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert!(!plan.target_dir.contains("()"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_file_artist_patterns() {
        // Plain "Artist - Title".
        assert_eq!(parse_file_artist("Rihanna - Umbrella.flac").as_deref(), Some("Rihanna"));
        // Feat act kept (the real-world Now-compilation name).
        assert_eq!(
            parse_file_artist(
                "Rihanna Feat. Drake Now That's What I Call Music, Vol. 78 Disc 2 04 - Rihann.flac"
            )
            .as_deref(),
            Some("Rihanna Feat. Drake")
        );
        // Dash form with feat.
        assert_eq!(
            parse_file_artist("Jay-Z feat. Alicia Keys - Empire State of Mind.mp3").as_deref(),
            Some("Jay-Z feat. Alicia Keys")
        );
        // Leading track number is a track, not an artist.
        assert_eq!(parse_file_artist("01 - Dream On.flac"), None);
        assert_eq!(parse_file_artist("01 Dream On.flac"), None);
        // Placeholders rejected.
        assert_eq!(parse_file_artist("Unknown Artist - Song.flac"), None);
        assert_eq!(parse_file_artist("Various Artists - Song.flac"), None);
        // No dash: first word only.
        assert_eq!(
            parse_file_artist("Metallica ...And Justice for All 01 - Blackened.flac").as_deref(),
            Some("Metallica")
        );
    }

    #[test]
    fn strip_render_artifacts_spares_real_names() {
        // Rendered-name pollution is stripped...
        assert_eq!(
            strip_render_artifacts("Olivia Rodrigo Singles (1994) 03"),
            "Olivia Rodrigo Singles"
        );
        assert_eq!(
            strip_render_artifacts("02. Tina Turner Singles (1994)"),
            "Tina Turner Singles"
        );
        assert_eq!(
            strip_render_artifacts("Queen Singles (1992) 07 Singles (1994)"),
            "Queen Singles (1992) 07 Singles"
        );
        // ...but real artist names are never touched.
        assert_eq!(strip_render_artifacts("Sum 41"), "Sum 41");
        assert_eq!(strip_render_artifacts("Maroon 5"), "Maroon 5");
        assert_eq!(strip_render_artifacts("The 1975"), "The 1975");
        assert_eq!(strip_render_artifacts("blink-182"), "blink-182");
        assert_eq!(strip_render_artifacts("2 Chainz"), "2 Chainz");
        assert_eq!(strip_render_artifacts("2Pac"), "2Pac");
        assert_eq!(strip_render_artifacts("UB40"), "UB40");
    }

    #[test]
    fn repair_artist_strips_render_suffixes() {
        // Album + folder-hint suffixes fall away after artifact stripping.
        assert_eq!(
            repair_artist("Olivia Rodrigo Singles (1994) 03", "Singles (1994)", ""),
            "Olivia Rodrigo"
        );
        assert_eq!(
            repair_artist("Olivia Rodrigo Singles (1994) 03", "", "Singles"),
            "Olivia Rodrigo"
        );
        assert_eq!(
            repair_artist(
                "Queen Singles (1992) 07 Singles (1994)",
                "Singles (1994)",
                "Singles"
            ),
            "Queen"
        );
        // Clean artists, equals and placeholders are left alone.
        assert_eq!(repair_artist("Olivia Rodrigo", "SOUR", "Singles"), "Olivia Rodrigo");
        assert_eq!(repair_artist("Singles", "Singles", ""), "Singles");
        assert_eq!(repair_artist("Sum 41", "", ""), "Sum 41");
        assert_eq!(repair_artist("Various Artists", "Compilation", ""), "Various Artists");
        assert_eq!(repair_artist("Unknown Artist", "", "Singles"), "Unknown Artist");
        assert_eq!(repair_artist("", "Singles", "Singles"), "");
    }

    #[test]
    fn tags_from_filename_repairs_rendered_artist() {
        // The live pollution shape: the Lidarr-format file name re-ingested
        // as artist when tags are missing.
        let t = tags_from_filename("inbox/Olivia Rodrigo Singles (1994) 03 - Good 4 U.mp3");
        assert_eq!(t.artist, "Olivia Rodrigo Singles");
        assert_eq!(t.title, "Good 4 U");
        // Folder hint strips the album word in the index pass itself.
        let t = tags_from_filename(
            "Olivia Rodrigo Singles (1994) 03/Singles/Olivia Rodrigo Singles (1994) 03 - Good 4 U.mp3",
        );
        assert_eq!(t.artist, "Olivia Rodrigo");
        // Ordinary names are untouched.
        let t = tags_from_filename("01 - Pink Floyd - Breathe.flac");
        assert_eq!(t.artist, "Pink Floyd");
        assert_eq!(t.track, Some(1));
    }

    #[test]
    fn group_plan_repairs_polluted_artist_to_artist_singles() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-repair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // The shape seen live: artist rendered as "Olivia Rodrigo Singles
        // (1994) 03", file inside .../Singles/ — the plan must route to
        // Olivia Rodrigo/Singles, not keep the polluted artist folder.
        fs::create_dir_all(root.join("Olivia Rodrigo Singles (1994) 03/Singles")).unwrap();
        let files: Vec<(String, TrackTags)> = vec![(
            "Olivia Rodrigo Singles (1994) 03/Singles/Good 4 U.mp3".to_string(),
            TrackTags {
                artist: "Olivia Rodrigo Singles (1994) 03".into(),
                title: "Good 4 U".into(),
                ..Default::default()
            },
        )];
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files,
            "Olivia Rodrigo Singles (1994) 03/Singles",
            "",
            None,
            "",
            None,
        );
        assert_eq!(
            plan.target_dir, "Olivia Rodrigo/Singles",
            "{:?}",
            plan.target_dir
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn filler_detection_whole_words_only() {
        let kws = vec![
            "intro".to_string(),
            "outro".to_string(),
            "interlude".to_string(),
        ];
        assert!(is_filler("Intro", &kws));
        assert!(is_filler("Interlude (Live)", &kws));
        assert!(is_filler("The Outro", &kws));
        assert!(is_filler("1. Interlude", &kws));
        assert!(!is_filler("Introspection", &kws));
        assert!(!is_filler("Main Song", &kws));
        assert!(!is_filler("", &kws));
    }

    #[test]
    fn filler_tracks_are_reported_but_not_moved() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-filler-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        fs::write(root.join("Album/01 - Intro.flac"), b"x").unwrap();
        fs::write(root.join("Album/02 - Real Song.flac"), b"x").unwrap();
        let t1 = TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: "Intro".into(),
            track: Some(1),
            ..Default::default()
        };
        let mut t2 = t1.clone();
        t2.title = "Real Song".into();
        t2.track = Some(2);
        let files = vec![
            ("Album/01 - Intro.flac".to_string(), t1),
            ("Album/02 - Real Song.flac".to_string(), t2),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert_eq!(plan.fillers.len(), 1);
        assert!(plan.fillers[0].contains("01 - Intro.flac"));
        // Albums stay whole: no subfolder routing, every file moves to album root.
        assert!(plan.moves.iter().all(|m| !m.to.contains("_filler")));
        assert!(plan
            .moves
            .iter()
            .any(|m| m.to.ends_with("02 - Real Song.flac")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn groups_scattered_files_by_album_metadata() {
        use crate::tags::TrackTags;
        let t = |artist: &str, album: &str, track: u32| TrackTags {
            album_artist: artist.into(),
            album: album.into(),
            artist: artist.into(),
            track: Some(track),
            ..Default::default()
        };
        let entries = vec![
            (
                "Scattered/A/01 - Song.flac".to_string(),
                t("Artist X", "Great Album", 1),
            ),
            (
                "Elsewhere/B/02 - Song.flac".to_string(),
                t("Artist X", "Great Album", 2),
            ),
            (
                "Scattered/A/01 - Solo.flac".to_string(),
                t("Artist Y", "Solo EP", 1),
            ),
            ("NOMETA/song.flac".to_string(), TrackTags::default()),
        ];
        let groups = group_entries(&entries);
        // The two scattered files with identical album metadata group together.
        assert!(groups.iter().any(|g| g.len() == 2
            && g.contains(&"Scattered/A/01 - Song.flac".to_string())
            && g.contains(&"Elsewhere/B/02 - Song.flac".to_string())));
        // No-metadata file falls back to its folder group.
        assert!(groups
            .iter()
            .any(|g| g.len() == 1 && g[0] == "NOMETA/song.flac"));
    }

    #[test]
    fn group_plan_detects_duplicates_by_track_number() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-dupe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        // Same track 3, same album, two IDENTICAL-size files (100% same content).
        fs::write(root.join("A/03 - Song.flac"), b"same-bytes-here").unwrap();
        fs::write(root.join("B/03 - Song.flac"), b"same-bytes-here").unwrap();
        let t1 = TrackTags {
            album_artist: "X".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(3),
            ..Default::default()
        };
        let files = vec![
            ("A/03 - Song.flac".to_string(), t1.clone()),
            ("B/03 - Song.flac".to_string(), t1),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert_eq!(plan.duplicates.len(), 1, "one duplicate pair");
        // Winner is the first file; the loser routes to the artist's Singles folder.
        assert_eq!(plan.duplicates[0].winner, "A/03 - Song.flac");
        assert_eq!(plan.duplicates[0].loser, "B/03 - Song.flac");
        assert!(
            plan.duplicates[0].target.starts_with("X/Singles/"),
            "target: {}",
            plan.duplicates[0].target
        );
        // FileSchema naming (not the raw stem): the loser reads like a single.
        assert_eq!(plan.duplicates[0].target, "X/Singles/X Album 03 - Song.flac");
        // Only the winner is moved into the album.
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, "A/03 - Song.flac");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn different_sizes_route_extra_copies_to_singles() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-ndupe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        // Same track, same album, but DIFFERENT sizes (e.g. different quality):
        // the larger copy stays in the album, the smaller one goes to Singles.
        fs::write(root.join("A/03 - Song.flac"), b"small").unwrap();
        fs::write(root.join("B/03 - Song.flac"), b"large-bytes-here").unwrap();
        let t1 = TrackTags {
            album_artist: "X".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(3),
            ..Default::default()
        };
        let files = vec![
            ("A/03 - Song.flac".to_string(), t1.clone()),
            ("B/03 - Song.flac".to_string(), t1),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        // Spec: extra copies of the same song route to Singles even when the
        // sizes differ (they used to stay behind and collide on the target
        // filename instead).
        assert_eq!(plan.duplicates.len(), 1, "extra copy routes to singles");
        assert_eq!(plan.duplicates[0].loser, "A/03 - Song.flac");
        assert!(plan.duplicates[0].winner.ends_with("B/03 - Song.flac"));
        // Winner moves to the album target; loser gets its own singles name —
        // no target collision remains.
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, "B/03 - Song.flac");
        assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn various_marker_accepts_wrapped_forms() {
        assert!(is_various_marker("Various Artists"));
        assert!(is_various_marker("[Various Artists]"));
        assert!(is_various_marker("(VA)"));
        assert!(is_various_marker("{v/a}"));
        assert!(!is_various_marker("Radiohead"));
        assert!(!is_various_marker("[Radiohead]"));
    }

    #[test]
    fn group_plan_leftovers_from_mb_tracklist() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lootrack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("inbox")).unwrap();
        for n in ["01 - Alpha", "02 - Beta", "03 - Gamma", "10 - Delta"] {
            fs::write(root.join(format!("inbox/{n}.flac")), n).unwrap();
        }
        let mk = |track: Option<u32>, title: &str| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: title.into(),
            track,
            ..Default::default()
        };
        let files = vec![
            ("inbox/01 - Alpha.flac".into(), mk(Some(1), "Alpha")),
            ("inbox/02 - Beta.flac".into(), mk(Some(2), "Beta")),
            ("inbox/03 - Gamma.flac".into(), mk(Some(3), "Gamma")),
            ("inbox/10 - Delta.flac".into(), mk(None, "Delta")),
        ];
        let tracks = vec![
            MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() },
            MbTrack { title: "Beta".into(), number: Some(2), ..Default::default() },
        ];
        // Majority (2/4 match) → Gamma (track#+title, matches nothing) is a
        // leftover; Delta has no track number so it is never routed out.
        let plan = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&tracks));
        assert_eq!(plan.leftovers, vec!["inbox/03 - Gamma.flac".to_string()]);
        assert_eq!(plan.moves.len(), 4);
        let lo = plan
            .moves
            .iter()
            .find(|m| m.from.contains("Gamma"))
            .expect("leftover is moved");
        assert_eq!(lo.to, "Artist/Singles/Artist Album 03 - Gamma.flac");
        assert!(plan
            .moves
            .iter()
            .any(|m| m.from.contains("Delta") && !m.to.contains("/Singles/")));

        // No tracklist → plain current behavior.
        let plan2 = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", None);
        assert!(plan2.leftovers.is_empty());
        assert_eq!(plan2.moves.len(), 4);

        // Minority match (1/4) → majority guard falls back: a tracklist that
        // doesn't look like this album routes nobody.
        let few = vec![MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() }];
        let plan3 = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&few));
        assert!(plan3.leftovers.is_empty(), "minority → fallback");
        assert_eq!(plan3.moves.len(), 4);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftover_match_by_recording_mbid_or_title_spares_file() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lomatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("inbox")).unwrap();
        fs::write(root.join("inbox/09 - Renamed.flac"), b"aaaaaaaaaa").unwrap();
        fs::write(root.join("inbox/misc.flac"), b"bbbbbbbbbb").unwrap();
        fs::write(root.join("inbox/05 - Alpha.flac"), b"cccccccccc").unwrap();
        let files = vec![
            (
                "inbox/09 - Renamed.flac".to_string(),
                TrackTags {
                    album_artist: "Artist".into(),
                    album: "Album".into(),
                    title: "Totally Wrong".into(),
                    track: Some(9),
                    mbid_recording: "REC-1".into(),
                    ..Default::default()
                },
            ),
            (
                "inbox/misc.flac".to_string(),
                TrackTags {
                    album_artist: "Artist".into(),
                    album: "Album".into(),
                    title: "Beta".into(),
                    track: None,
                    ..Default::default()
                },
            ),
            (
                "inbox/05 - Alpha.flac".to_string(),
                TrackTags {
                    album_artist: "Artist".into(),
                    album: "Album".into(),
                    title: "Alpha".into(),
                    track: Some(5),
                    ..Default::default()
                },
            ),
        ];
        let tracks = vec![
            MbTrack { title: "Alpha".into(), number: Some(1), recording_mbid: "REC-1".into(), ..Default::default() },
            MbTrack { title: "Beta".into(), number: Some(2), ..Default::default() },
        ];
        // File 1 fits via recording MBID (title and track number both wrong);
        // files 2 and 3 fit via title (one has no track number, one a wrong
        // one). Nobody is routed out — and the group is a Normal bucket
        // (3 files), so its target is the album folder, not Singles.
        let plan = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&tracks));
        assert_eq!(plan.bucket, Bucket::Normal);
        assert!(plan.leftovers.is_empty());
        assert_eq!(plan.moves.len(), 3);
        assert!(!plan.moves.iter().any(|m| m.to.contains("/Singles/")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftover_same_name_collision_disambiguates() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-loocol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        // Same rendered name, different sizes: the duplicate rule now routes
        // the smaller copy to Singles first, and the larger copy is a leftover
        // (not on the tracklist) that also lands in Singles — both end up
        // there without ever colliding on one target name.
        fs::write(root.join("A/01 - Alpha.flac"), b"a").unwrap();
        fs::write(root.join("B/02 - Beta.flac"), b"bb").unwrap();
        fs::write(root.join("A/03 - Gamma.flac"), b"xx").unwrap();
        fs::write(root.join("B/03 - Gamma.flac"), b"yyy").unwrap();
        let mk = |track: u32, title: &str| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: title.into(),
            track: Some(track),
            ..Default::default()
        };
        let files = vec![
            ("A/01 - Alpha.flac".into(), mk(1, "Alpha")),
            ("B/02 - Beta.flac".into(), mk(2, "Beta")),
            ("A/03 - Gamma.flac".into(), mk(3, "Gamma")),
            ("B/03 - Gamma.flac".into(), mk(3, "Gamma")),
        ];
        let tracks = vec![
            MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() },
            MbTrack { title: "Beta".into(), number: Some(2), ..Default::default() },
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "A", "", None, "", Some(&tracks));
        // Duplicate rule fires first (same album/title/track, different
        // sizes): smaller copy A is the duplicate loser, larger copy B is the
        // only leftover (not on the MB tracklist).
        assert_eq!(plan.duplicates.len(), 1, "{:?}", plan.duplicates);
        assert_eq!(plan.duplicates[0].loser, "A/03 - Gamma.flac");
        assert_eq!(plan.leftovers.len(), 1, "{:?}", plan.leftovers);
        assert_eq!(plan.leftovers[0], "B/03 - Gamma.flac");
        // Both end in Singles: the duplicate claims the clean name first, the
        // leftover gets the disambiguated one — no collision either way.
        assert_eq!(
            plan.duplicates[0].target,
            "Artist/Singles/Artist Album 03 - Gamma.flac"
        );
        let tos: Vec<&str> = plan
            .moves
            .iter()
            .filter(|m| m.to.contains("/Singles/"))
            .map(|m| m.to.as_str())
            .collect();
        assert_eq!(tos, vec!["Artist/Singles/Artist Album 03 - Gamma (from Album).flac"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tracklist_split_skipped_for_singles_bucket() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lobucket-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("inbox")).unwrap();
        fs::write(root.join("inbox/01 - Alpha.flac"), b"a").unwrap();
        fs::write(root.join("inbox/02 - Beta.flac"), b"bb").unwrap();
        let mk = |track: u32, title: &str| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: title.into(),
            track: Some(track),
            ..Default::default()
        };
        let files = vec![
            ("inbox/01 - Alpha.flac".into(), mk(1, "Alpha")),
            ("inbox/02 - Beta.flac".into(), mk(2, "Beta")),
        ];
        // 2 files < incompleteAlbumMinTracks (3) → Singles bucket: the whole
        // group already lives in Singles, so there is nothing to split.
        let tracks = vec![MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() }];
        let plan = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&tracks));
        assert_eq!(plan.bucket, Bucket::Singles);
        assert!(plan.leftovers.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_moves_all_files_to_one_target() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-gmove-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("One")).unwrap();
        fs::create_dir_all(root.join("Two")).unwrap();
        fs::write(root.join("One/1.flac"), b"x").unwrap();
        fs::write(root.join("Two/2.flac"), b"x").unwrap();
        let tags = TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            track: Some(1),
            ..Default::default()
        };
        let mut tags2 = tags.clone();
        tags2.track = Some(2);
        let files = vec![
            ("One/1.flac".to_string(), tags),
            ("Two/2.flac".to_string(), tags2),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert_eq!(plan.moves.len(), 2);
        // Both land in the same target album dir.
        assert!(plan
            .moves
            .iter()
            .all(|m| m.to.starts_with(&plan.target_dir)));
        apply_group_plan(&root, &plan, &Config::default()).unwrap();
        let target = root.join(&plan.target_dir);
        let files_after = std::fs::read_dir(&target)
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .count();
        assert_eq!(files_after, 2, "both files moved into the target dir");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_group_plan_to_lands_files_in_dest_library() {
        let base = std::env::temp_dir().join(format!("nd-organizer-xlib-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("src");
        let dest = base.join("dest");
        fs::create_dir_all(root.join("inbox")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(root.join("inbox/track.mp3"), b"x").unwrap();
        let plan = GroupPlan {
            bucket: Bucket::Singles,
            target_dir: "Artist/Singles".into(),
            moves: vec![FileMove {
                from: "inbox/track.mp3".to_string(),
                to: "Artist/Singles/track.mp3".to_string(),
                sidecars: Vec::new(),
            }],
            ..Default::default()
        };
        apply_group_plan_to(&root, &dest, &plan, &Config::default()).unwrap();
        assert!(
            dest.join("Artist/Singles/track.mp3").exists(),
            "file must land in the destination library"
        );
        assert!(!root.join("Artist/Singles/track.mp3").exists());
        assert!(!root.join("inbox/track.mp3").exists(), "source gone");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn emptied_artist_folder_with_leftovers_is_wiped_after_the_move() {
        // The "2 Chainz" case: the last album moves out, junk (cover.jpg)
        // keeps the folder non-empty, and plain remove_dir never fires - the
        // post-move chain must wipe the junk AND the emptied artist dir,
        // while never touching the root or a sibling that still has audio.
        let root =
            std::env::temp_dir().join(format!("nd-organizer-chainwipe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist A/Album (2000)")).unwrap();
        fs::write(root.join("Artist A/Album (2000)/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Artist A/cover.jpg"), b"j").unwrap();
        fs::create_dir_all(root.join("Artist B")).unwrap();
        fs::write(root.join("Artist B/keep.flac"), b"x").unwrap();
        let tags = TrackTags {
            album: "New Album".into(),
            album_artist: "Other Artist".into(),
            title: "Song".into(),
            track: Some(1),
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> =
            vec![("Artist A/Album (2000)/01 - Song.flac".into(), tags)];
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files,
            "Artist A/Album (2000)",
            "",
            None,
            "",
            None,
        );
        apply_group_plan(&root, &plan, &Config::default()).unwrap();
        assert!(
            !root.join("Artist A").exists(),
            "emptied artist dir (junk included) must be wiped with the move"
        );
        assert!(root.exists(), "library root must never be wiped");
        assert!(
            root.join("Artist B/keep.flac").exists(),
            "sibling with audio must survive"
        );
        let _ = fs::remove_dir_all(&root);
    }
