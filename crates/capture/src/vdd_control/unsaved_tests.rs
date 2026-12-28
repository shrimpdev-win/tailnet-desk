use super::tests::{path, resolved};
use super::unsaved::{Connected, Screens, Seen, Unsaved};
use super::*;
use crate::topology::Connector;
use windows::Win32::Devices::Display::*;

/// Virtual screens of 1920x1080 side by side, as Windows shows them when they are on.
fn screens(count: u32) -> Config {
    let mut config = (0..count).fold(Config::default(), |config, slot| {
        resolved(config.extend(path(2, slot), 1920, 1080, 60).unwrap())
    });
    for p in &mut config.paths {
        p.targetInfo.scaling = DISPLAYCONFIG_SCALING_IDENTITY;
    }
    config
}

/// The same screens as `QDC_DATABASE_CURRENT` gave them on a real PC: another scaling, and
/// no total size of the signal.
fn in_database(mut config: Config) -> Config {
    for p in &mut config.paths {
        p.targetInfo.scaling = DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX;
    }
    for m in &mut config.modes {
        if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET {
            m.Anonymous.targetMode.targetVideoSignalInfo.totalSize = Default::default();
        }
    }
    config
}

fn connected(count: u32) -> Connected {
    let monitor = |slot| Connector {
        device: format!("monitor {slot}"),
        instance: slot,
        technology: 0,
        edid: (1, 1),
    };
    (0..count)
        .map(|slot| ((0, 2, slot), monitor(slot)))
        .collect()
}

#[derive(Clone)]
struct Pc {
    connected: u32,
    stored: Config,
    active: Config,
    /// A temporary resolution, the lock screen, or Windows is changing the screens.
    unreadable: bool,
}

impl Pc {
    /// `count` monitors, and the ones of `removed` were taken away without being stored.
    fn after_removal(count: u32, removed: &[u32]) -> (Self, Unsaved) {
        let mut pc = Self {
            connected: count,
            stored: in_database(screens(count)),
            active: screens(count),
            unreadable: false,
        };
        let mut state = Unsaved::default();
        for id in removed {
            pc.active = pc.active.without((0, 2, *id)).unwrap();
            assert!(state.add((0, 2, *id), pc.seen()));
        }
        (pc, state)
    }

    fn seen(&self) -> Seen {
        Seen::new(connected(self.connected), &self.stored, self.active.clone()).unwrap()
    }

    fn fake(&self) -> Fake {
        Fake {
            pc: self.clone(),
            next: None,
            reads: 0,
            failing: false,
            stores: 0,
        }
    }

    /// How it ends, with what was stored.
    fn run(&self, state: &mut Unsaved) -> (String, usize) {
        let (mut fake, lock) = (self.fake(), Mutex::new(()));
        let ended = (0..20).find_map(|_| state.step(&lock, &mut fake));
        (ended.expect("it never ends"), fake.stores)
    }
}

struct Fake {
    pc: Pc,
    /// The screens from this read on.
    next: Option<(u32, Pc)>,
    reads: u32,
    failing: bool,
    stores: usize,
}

impl Screens for Fake {
    fn read(&mut self) -> Option<Seen> {
        self.reads += 1;
        if self.next.as_ref().is_some_and(|(at, _)| *at == self.reads) {
            self.pc = self.next.take().unwrap().1;
        }
        (!self.pc.unreadable).then(|| self.pc.seen())
    }

    fn validate(&mut self, _: &Config) -> Result<()> {
        Ok(())
    }

    fn store(&mut self, layout: &Config) -> Result<()> {
        self.stores += 1;
        if self.failing {
            return Err(error("display apply failed"));
        }
        assert_eq!(layout.placements()?, self.pc.active.placements()?);
        self.pc.stored = in_database(layout.clone());
        Ok(())
    }
}

fn source_mode(config: &mut Config, screen: usize) -> &mut DISPLAYCONFIG_SOURCE_MODE {
    // SAFETY: extend() and resolved() put a source mode before each target mode.
    unsafe { &mut config.modes[2 * screen].Anonymous.sourceMode }
}

fn signal(config: &mut Config, screen: usize) -> &mut DISPLAYCONFIG_VIDEO_SIGNAL_INFO {
    // SAFETY: As in source_mode().
    unsafe {
        &mut config.modes[2 * screen + 1]
            .Anonymous
            .targetMode
            .targetVideoSignalInfo
    }
}

#[test]
fn session_activation_uses_the_pre_growth_layout_and_never_saves_a_preview() {
    let headless = Activation::new(true, &Config::default());
    let manual = Activation::new(false, &screens(1));
    let session = Activation::new(true, &screens(1));
    for permanent in [headless, manual] {
        assert_eq!(permanent, Activation::Permanent);
        assert!(permanent.save().permits(false, || true));
        assert!(!permanent.save().permits(true, || true));
        assert!(!permanent.save().permits(false, || false));
        assert!(permanent.save().rollback(true));
        assert!(!permanent.save().rollback(false));
    }
    assert_eq!(session, Activation::Session);
    assert!(!session.save().permits(false, || panic!()));
    assert!(!session.save().rollback(true));
}

#[test]
fn session_preview_skips_a_detached_database_slot_even_after_growth() {
    let mut inv = Inventory {
        config: screens(1),
        nodes: HashMap::from([((0, 2), 501)]),
        source_names: HashMap::new(),
        unresolved_adapters: false,
    };
    let stored = in_database(screens(2));
    let pending = Seen::new(connected(3), &stored, screens(1)).unwrap();
    inv.config.paths.push(path(2, 1));
    assert!(inv.unused().is_some());
    assert!(inv.unused_where(|id| pending.preview_slot(id)).is_none());
    inv.config.paths.push(path(2, 2));
    let spare = inv.unused_where(|id| pending.preview_slot(id)).unwrap();
    assert_eq!(target(&spare), (0, 2, 2));
    let stacked = Seen::new(connected(3), &in_database(screens(1)), screens(2)).unwrap();
    assert!(stacked.preview_slot(target(&spare)));
    let saved = Seen::new(connected(3), &in_database(screens(3)), screens(2)).unwrap();
    assert!(!saved.preview_slot(target(&spare)));
    assert!(!saved.unchanged_database(&stacked));
}

#[test]
fn session_unpublished_rollback_requires_an_unused_id_and_the_exact_addition() {
    let changed = (0, 2, 1);
    let plan = screens(1).extend(path(2, 1), 1920, 1080, 60).unwrap();
    let live = resolved(plan.clone()).placements().unwrap();
    let undo = |next, observed: &[Placement]| {
        unpublished_addition(8, next, &plan, changed, Some(&live), observed)
    };
    assert!(undo(8, &live));
    assert!(!undo(9, &live));
    assert!(!undo(10, &live));
    let mut edited = live.clone();
    edited[1].mode.width -= 1;
    assert!(!undo(8, &edited));
    assert!(!unpublished_addition(
        8,
        8,
        &plan,
        changed,
        Some(&edited),
        &edited
    ));
}

#[test]
fn session_failed_detach_defers_only_the_proven_database_removal() {
    let last = (0, 2, 2);
    let ids = connected(3);
    let old = Seen::new(connected(2), &in_database(screens(2)), screens(2)).unwrap();
    let (mut pc, _) = Pc::after_removal(3, &[2]);
    let proof = Seen::new(ids.clone(), &pc.stored, screens(3)).unwrap();
    let save = dynamic::growth_save(&old, &proof, last, &ids[&last]).unwrap();
    assert!(matches!(save, Save::Detach(_)));
    assert!(!save.permits(true, || panic!()));
    assert!(!proof.detached(&proof, last));
    assert!(pc.seen().detached(&proof, last));
    let mut state = Unsaved::default();
    assert!(state.add(last, pc.seen()));
    pc.unreadable = true;
    let mut fake = pc.fake();
    assert!(state.step(&Mutex::new(()), &mut fake).is_none());
    assert_eq!(fake.stores, 0);
    pc.unreadable = false;
    assert_eq!(pc.run(&mut state).1, 1);

    let mut swapped = ids.clone();
    swapped.get_mut(&last).unwrap().instance += 10;
    let replaced = Seen::new(swapped, &pc.stored, pc.active.clone()).unwrap();
    assert!(!replaced.detached(&proof, last));
    pc.active.paths.swap(0, 1);
    assert!(!pc.seen().detached(&proof, last));
    pc.active.paths.swap(0, 1);
    source_mode(&mut pc.active, 1).position.y += 1;
    assert!(!pc.seen().detached(&proof, last));
    pc.active = screens(2);
    pc.stored = in_database(screens(2));
    assert!(!pc.seen().detached(&proof, last));
    let preview = Seen::new(ids.clone(), &pc.stored, screens(3)).unwrap();
    assert!(matches!(
        dynamic::growth_save(&old, &preview, last, &ids[&last]),
        Some(Save::Preview)
    ));
    pc.stored.paths.swap(0, 1);
    let drift = Seen::new(ids.clone(), &pc.stored, screens(3)).unwrap();
    assert!(dynamic::growth_save(&old, &drift, last, &ids[&last]).is_none());
}

#[test]
fn session_rollback_requires_the_secondary_as_it_was_previewed() {
    let before = screens(1);
    let applied = screens(2).placements().unwrap();
    let changed = (0, 2, 1);
    let undo = |now: &[Placement]| safe_to_undo_addition(&before, changed, Some(&applied), now);
    assert!(undo(&applied));
    assert!(!undo(&applied[1..]));
    assert!(!safe_to_undo_addition(&before, changed, None, &applied));
    let mut edited = applied.clone();
    edited[1].mode.width -= 10;
    assert!(!undo(&edited));
    edited[1].mode.position.x = 0;
    assert!(!safe_to_undo_addition(
        &before,
        changed,
        Some(&edited),
        &edited
    ));
}

#[test]
fn session_survivors_block_manual_saves_and_rollback_after_a_driver_save() {
    let all = screens(3);
    let ids = connected(3);
    let last = (0, 2, 2);
    let unsaved = Seen::new(ids.clone(), &in_database(screens(1)), all.clone()).unwrap();
    assert!(!unsaved.can_store(last));
    assert!(!unsaved.can_store((0, 2, 3)));

    let saved = Seen::new(ids.clone(), &in_database(all.clone()), all.clone()).unwrap();
    let protected = [ids[&(0, 2, 1)].clone(), ids[&last].clone()];
    assert!(saved.protected(Some(last), &protected));
    assert!(saved.protected(None, &protected));
    assert!(!saved.protected(Some(last), &protected[1..]));
    assert!(!saved.unchanged_database(&unsaved));
    assert!(saved.can_store(last));
    let mut edited = all.clone();
    source_mode(&mut edited, 1).position.y += 10;
    let live = Seen::new(ids, &in_database(all.clone()), edited.clone()).unwrap();
    assert!(!live.only_change(&saved, last));
    assert!(live.only_change(&saved, (0, 2, 1)));
    assert!(!saved.can_restore(&saved, &edited));
    assert!(!saved.can_restore(&unsaved, &all));
    assert!(saved.can_restore(&saved, &all));
}

#[test]
fn session_growth_and_manual_add_need_a_clean_baseline_but_previews_can_stack() {
    let first = Seen::new(connected(3), &in_database(screens(1)), screens(2)).unwrap();
    let both = Seen::new(connected(3), &in_database(screens(1)), screens(3)).unwrap();
    for active in [first, both] {
        assert!(!active.ready_to_add(true));
        assert!(!active.ready_to_add(false));
        let preview = Activation::new(true, &screens(2)).save();
        assert!(!preview.permits(false, || panic!()));
    }
    let clean = Seen::new(connected(3), &in_database(screens(1)), screens(1)).unwrap();
    assert!(clean.ready_to_add(true));
    assert!(clean.ready_to_add(false));
}

#[test]
fn session_growth_distinguishes_a_vacancy_preview_and_reordered_database() {
    let ids = connected(3);
    let last = (0, 2, 2);
    let id = &ids[&last];
    let old = Seen::new(connected(2), &in_database(screens(2)), screens(2)).unwrap();
    let off = Seen::new(ids.clone(), &in_database(screens(2)), screens(2)).unwrap();
    assert!(off.grew_by(&old, last, id));
    assert!(!off.secondary_added(&old, last, id));
    let preview = Seen::new(ids.clone(), &in_database(screens(2)), screens(3)).unwrap();
    assert!(preview.secondary_added(&old, last, id));
    assert!(Activation::Session.verified(&preview, last));
    assert!(!Activation::Permanent.verified(&preview, last));
    assert!(!preview.preview_only((0, 2, 1)));
    let saved = Seen::new(ids.clone(), &in_database(screens(3)), screens(3)).unwrap();
    assert!(saved.new_secondary(&old, last, id));
    assert!(Activation::Permanent.verified(&saved, last));
    assert!(!Activation::Session.verified(&saved, last));

    let mut reordered = screens(3);
    reordered.paths.swap(0, 1);
    let stored = in_database(reordered.clone());
    let changed = Seen::new(ids.clone(), &stored, reordered).unwrap();
    assert!(changed.stored_exactly());
    assert!(!changed.secondary_added(&old, last, id));
    assert!(!changed.new_secondary(&old, last, id));
    assert!(!changed.preview_only(last));
}

#[test]
fn a_scaled_hotplug_can_be_detached_but_its_scaling_cannot_be_saved() {
    let old = Seen::new(connected(1), &in_database(screens(1)), screens(1)).unwrap();
    let ids = connected(2);
    let added = (0, 2, 1);
    let mut live = screens(2);
    let mode = source_mode(&mut live, 1);
    mode.width = 1280;
    mode.height = 800;
    let saved = in_database(live.clone());
    let seen = |active, stored: &Config| Seen::new(ids.clone(), stored, active).unwrap();
    let proof = seen(live.clone(), &saved);
    let rollback = |s: &Seen| {
        matches!(
            dynamic::growth_save(&old, s, added, &ids[&added]),
            Some(Save::Detach(_))
        )
    };
    assert!(rollback(&proof));
    assert!(!proof.can_store(added));
    assert!(!proof.can_detach((0, 2, 0)));
    assert!(!proof.ready_to_add(true));
    assert!(seen(screens(1), &saved).detached(&proof, added));

    let mut moved = live.clone();
    source_mode(&mut moved, 1).position.y += 1;
    assert!(!rollback(&seen(moved, &saved)));
    let mut changed = saved.clone();
    signal(&mut changed, 1).pixelRate += 1;
    assert!(!rollback(&seen(live.clone(), &changed)));
    let mut stretched = saved.clone();
    stretched.paths[1].targetInfo.scaling = DISPLAYCONFIG_SCALING_STRETCHED;
    assert!(!rollback(&seen(live.clone(), &stretched)));
    let mut resized = live.clone();
    source_mode(&mut resized, 0).height = 800;
    let stored = in_database(resized.clone());
    assert!(!seen(resized, &stored).can_detach(added));
    source_mode(&mut live, 1).width = 2560;
    let stored = in_database(live.clone());
    assert!(!rollback(&seen(live, &stored)));
}

#[test]
fn session_detach_requires_one_new_stored_secondary_and_unchanged_survivors() {
    let snapshot = |count| {
        Seen::new(
            connected(count),
            &in_database(screens(count)),
            screens(count),
        )
        .unwrap()
    };
    let old = snapshot(2);
    let now = snapshot(3);
    let last = (0, 2, 2);
    let ids = connected(3);
    let added = &ids[&last];
    assert!(now.new_secondary(&old, last, added));
    assert!(!Save::Detach(&now).rollback(true));
    assert!(!now.new_secondary(&old, (0, 2, 1), &ids[&(0, 2, 1)]));
    assert!(!now.new_secondary(&snapshot(1), last, added));
    let preview = Seen::new(ids.clone(), &in_database(screens(2)), screens(3)).unwrap();
    assert!(!preview.new_secondary(&old, last, added));

    for screen in [1, 2] {
        let mut changed = screens(3);
        source_mode(&mut changed, screen).position.x = 0;
        let edited = Seen::new(ids.clone(), &in_database(changed.clone()), changed).unwrap();
        assert!(!edited.new_secondary(&old, last, added));
    }
    let mut swapped = ids.clone();
    swapped.get_mut(&(0, 2, 0)).unwrap().instance += 10;
    let replaced = Seen::new(swapped, &in_database(screens(3)), screens(3)).unwrap();
    assert!(!replaced.new_secondary(&old, last, added));
}

#[test]
fn a_removal_at_a_temporary_resolution_is_stored_once_that_is_gone() {
    let (pc, mut state) = Pc::after_removal(2, &[1]);
    let lock = Mutex::new(());
    let mut fake = pc.fake();
    fake.pc.unreadable = true;
    for _ in 0..50 {
        assert_eq!(state.step(&lock, &mut fake), None);
    }
    assert_eq!(fake.stores, 0);
    fake.pc.unreadable = false;
    assert_eq!(state.step(&lock, &mut fake).unwrap(), "stored");
    let left = fake.pc.stored.placements().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].target, (0, 2, 0));
    // Several go together.
    let (pc, mut state) = Pc::after_removal(4, &[1, 3]);
    assert_eq!(pc.run(&mut state), ("stored".into(), 1));
}

#[test]
fn whatever_the_user_stored_meanwhile_wins() {
    let (pc, _) = Pc::after_removal(3, &[2]);
    let lock = Mutex::new(());
    let mut other = pc.clone();
    source_mode(&mut other.stored, 1).position.x = -1920;
    let mut plugged = pc.clone();
    plugged.connected += 1;
    let mut without = pc.clone();
    without.stored = in_database(pc.active.clone());
    for (name, changed) in [("moved", other), ("plugged", plugged), ("off", without)] {
        // Before the first look, and between the reads around the validation.
        for read in 1..=3 {
            let (_, mut state) = Pc::after_removal(3, &[2]);
            let mut fake = pc.fake();
            fake.next = Some((read, changed.clone()));
            let ended = state.step(&lock, &mut fake).unwrap();
            assert!(ended.starts_with("dropped, "), "{name}: {ended}");
            // The first look has no lock, so a second one under it decides.
            assert_eq!((fake.reads, fake.stores), (read.max(2), 0), "{name}");
        }
    }
}

#[test]
fn an_active_layout_that_somebody_changed_is_not_stored() {
    type Change = fn(&mut Config);
    let changes: [(&str, Change); 15] = [
        ("mode", |c| source_mode(c, 1).position.y = 40),
        ("mode", |c| source_mode(c, 1).width = 1280),
        ("rotation", |c| {
            c.paths[1].targetInfo.rotation = DISPLAYCONFIG_ROTATION_ROTATE180;
        }),
        ("refresh", |c| {
            c.paths[1].targetInfo.refreshRate.Numerator = 59
        }),
        ("refresh", |c| {
            c.paths[1].targetInfo.refreshRate = Default::default()
        }),
        ("scaling", |c| {
            c.paths[1].targetInfo.scaling = DISPLAYCONFIG_SCALING_STRETCHED;
        }),
        ("scanline", |c| {
            c.paths[1].targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_INTERLACED;
        }),
        ("signal", |c| signal(c, 1).vSyncFreq.Numerator = 59),
        ("scaling", |c| signal(c, 1).activeSize.cx = 2560),
        ("source", |c| {
            c.paths[1].sourceInfo.id = 7;
            c.modes[2].id = 7;
        }),
        ("source", |c| c.paths.swap(0, 1)),
        ("flags 0x5, stored 0x1", |c| c.paths[1].flags |= 4),
        ("screens 1, stored 2", |c| {
            *c = c.without((0, 2, 1)).unwrap()
        }),
        ("screens 3, stored 2", |c| {
            *c = resolved(c.extend(path(3, 0), 1920, 1080, 60).unwrap());
        }),
        ("screens 0, stored 2", |c| c.paths.clear()),
    ];
    for (name, change) in changes {
        let (mut pc, mut state) = Pc::after_removal(3, &[2]);
        change(&mut pc.active);
        let (ended, stores) = pc.run(&mut state);
        assert!(ended.starts_with(&format!("dropped, {name}")), "{ended}");
        assert_eq!(stores, 0, "{name}");
    }
}

#[test]
fn the_same_rate_may_be_another_fraction() {
    let (mut pc, mut state) = Pc::after_removal(2, &[1]);
    let rate = DISPLAYCONFIG_RATIONAL {
        Numerator: 60_000,
        Denominator: 1_000,
    };
    pc.active.paths[0].targetInfo.refreshRate = rate;
    signal(&mut pc.active, 0).vSyncFreq = rate;
    assert_eq!(pc.run(&mut state).0, "stored");
}

#[test]
fn a_stored_scaling_counts_only_where_something_is_scaled() {
    let ends = |rotation, size: (u32, u32), active, stored| {
        let mut all = screens(2);
        all.paths[0].targetInfo.rotation = rotation;
        source_mode(&mut all, 0).width = size.0;
        source_mode(&mut all, 0).height = size.1;
        all.paths[0].targetInfo.scaling = active;
        let mut database = in_database(all.clone());
        database.paths[0].targetInfo.scaling = stored;
        let pc = Pc {
            connected: 2,
            stored: database,
            active: all.without((0, 2, 1)).unwrap(),
            unreadable: false,
        };
        let mut state = Unsaved::default();
        assert!(state.add((0, 2, 1), pc.seen()));
        pc.run(&mut state).0
    };
    let (none, turned) = (
        DISPLAYCONFIG_ROTATION_IDENTITY,
        DISPLAYCONFIG_ROTATION_ROTATE90,
    );
    let (identity, max) = (
        DISPLAYCONFIG_SCALING_IDENTITY,
        DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX,
    );
    assert_eq!(ends(none, (1920, 1080), identity, max), "stored");
    assert_eq!(ends(turned, (1080, 1920), identity, max), "stored");
    let smaller = ends(none, (1280, 720), identity, max);
    assert!(smaller.starts_with("dropped, scaling 1, stored 4"));
    let not_turned = ends(turned, (1920, 1080), identity, max);
    assert!(not_turned.starts_with("dropped, scaling"));
    let (stretched, centered) = (
        DISPLAYCONFIG_SCALING_STRETCHED,
        DISPLAYCONFIG_SCALING_CENTERED,
    );
    let other = ends(none, (1920, 1080), stretched, centered);
    assert!(other.starts_with("dropped, scaling 3, stored 2"), "{other}");
}

#[test]
fn a_moment_of_another_layout_or_of_none_is_waited_for() {
    let (pc, mut state) = Pc::after_removal(2, &[1]);
    let lock = Mutex::new(());
    let mut fake = pc.fake();
    source_mode(&mut fake.pc.active, 0).width = 1280;
    assert_eq!(state.step(&lock, &mut fake), None);
    assert_eq!(state.step(&lock, &mut fake), None);
    // An unreadable layout is no other one, before the lock is there and under it.
    fake.pc.unreadable = true;
    for _ in 0..5 {
        assert_eq!(state.step(&lock, &mut fake), None);
    }
    fake.pc = pc.clone();
    let mut unreadable = pc.clone();
    unreadable.unreadable = true;
    fake.next = Some((fake.reads + 3, unreadable));
    assert_eq!(state.step(&lock, &mut fake), None);
    assert_eq!(fake.stores, 0);
    fake.pc = pc;
    assert_eq!(state.step(&lock, &mut fake).unwrap(), "stored");
}

#[test]
fn a_change_of_the_screens_goes_first_and_is_never_held_up_by_a_look() {
    let (pc, mut state) = Pc::after_removal(2, &[1]);
    let lock = Mutex::new(());
    let mut fake = pc.fake();
    let changing = lock.lock().unwrap();
    for _ in 0..10 {
        assert_eq!(state.step(&lock, &mut fake), None);
    }
    assert_eq!((fake.reads, fake.stores), (10, 0));
    drop(changing);
    assert_eq!(state.step(&lock, &mut fake).unwrap(), "stored");
}

#[test]
fn a_driver_that_refuses_is_asked_five_times() {
    let (pc, mut state) = Pc::after_removal(2, &[1]);
    let lock = Mutex::new(());
    let mut fake = pc.fake();
    fake.failing = true;
    let looks = (1..20).find(|_| state.step(&lock, &mut fake).is_some());
    assert_eq!((looks, fake.stores), (Some(5), 5));
}

#[test]
fn a_monitor_that_is_on_again_leaves_the_note() {
    let (mut pc, mut state) = Pc::after_removal(3, &[1, 2]);
    pc.active = screens(3).without((0, 2, 2)).unwrap();
    assert_eq!(pc.run(&mut state), ("stored".into(), 1));
    let (mut pc, mut state) = Pc::after_removal(3, &[2]);
    pc.active = screens(3);
    let (ended, stores) = pc.run(&mut state);
    assert_eq!(
        (ended.as_str(), stores),
        ("dropped, the monitor is on again", 0)
    );
}

#[test]
fn an_addition_that_is_only_tried_out_does_not_end_the_note() {
    let (pc, mut state) = Pc::after_removal(3, &[1, 2]);
    let lock = Mutex::new(());
    let mut fake = pc.fake();
    // The preview holds the lock. It turns one or both on again, or another one off.
    let adding = lock.lock().unwrap();
    for active in [
        screens(3).without((0, 2, 2)).unwrap(),
        screens(3),
        resolved(pc.active.extend(path(3, 0), 1920, 1080, 60).unwrap()),
    ] {
        fake.pc.active = active;
        for _ in 0..5 {
            assert_eq!(state.step(&lock, &mut fake), None);
        }
    }
    // It failed and was undone.
    fake.pc = pc;
    drop(adding);
    assert_eq!(state.step(&lock, &mut fake).unwrap(), "stored");
    assert_eq!(fake.pc.stored.placements().unwrap().len(), 1);
}

#[test]
fn a_monitor_added_again_before_the_next_removal_is_not_removed_with_it() {
    let (mut pc, mut state) = Pc::after_removal(3, &[1]);
    // It is on again, and another one goes, all before the next look.
    pc.active = screens(3).without((0, 2, 2)).unwrap();
    assert!(state.add((0, 2, 2), pc.seen()));
    // Something else turns the first one off for a moment.
    let lock = Mutex::new(());
    let mut fake = pc.fake();
    fake.pc.active = pc.active.without((0, 2, 1)).unwrap();
    assert_eq!(state.step(&lock, &mut fake), None);
    assert_eq!(fake.stores, 0);
    fake.pc = pc;
    assert_eq!(state.step(&lock, &mut fake).unwrap(), "stored");
    assert_eq!(fake.pc.stored.placements().unwrap().len(), 2);

    // The same if only a look under the lock has seen it on, and could not store yet.
    let (mut pc, mut state) = Pc::after_removal(3, &[1, 2]);
    pc.active = screens(3).without((0, 2, 2)).unwrap();
    let mut fake = pc.fake();
    let mut unreadable = pc.clone();
    unreadable.unreadable = true;
    fake.next = Some((3, unreadable));
    assert_eq!(state.step(&lock, &mut fake), None);
    fake.pc = pc.clone();
    fake.pc.active = pc.active.without((0, 2, 1)).unwrap();
    assert_eq!(state.step(&lock, &mut fake), None);
    assert_eq!(fake.stores, 0);
}

#[test]
fn a_later_removal_joins_only_if_nothing_was_stored_in_between() {
    let (mut pc, mut state) = Pc::after_removal(3, &[1]);
    // The user stores another place for the first removed one, then the second one goes.
    source_mode(&mut pc.stored, 1).position.y = 40;
    pc.active = pc.active.without((0, 2, 2)).unwrap();
    assert!(state.add((0, 2, 2), pc.seen()));
    let (ended, stores) = pc.run(&mut state);
    assert_eq!(
        (ended.as_str(), stores),
        ("dropped, screens 1, stored 2", 0)
    );
    // What the database does not have needs no note.
    pc.stored = in_database(pc.active.clone());
    assert!(!Unsaved::default().add((0, 2, 2), pc.seen()));
}

#[test]
fn a_layout_with_a_clone_or_without_its_primary_screen_is_not_stored() {
    let mut pc = Pc::after_removal(2, &[1]).0;
    let mut all = screens(2);
    let mut twin = all.paths[0];
    twin.targetInfo.id = 5;
    all.paths.push(twin);
    let all = resolved(all);
    pc.stored = in_database(all.clone());
    pc.active = all.without((0, 2, 1)).unwrap();
    let mut state = Unsaved::default();
    assert!(state.add((0, 2, 1), pc.seen()));
    let ended = pc.run(&mut state);
    assert_eq!(ended, ("dropped, a duplicated screen".into(), 0));

    let (pc, mut state) = Pc::after_removal(2, &[0]);
    assert_eq!(pc.run(&mut state), ("dropped, no primary screen".into(), 0));
}

#[test]
#[ignore = "read-only comparison of the stored and the active layout of this PC"]
fn local_stored_layout_is_the_active_one() {
    let database = Config::query(QDC_DATABASE_CURRENT).unwrap();
    let now = Config::query(QDC_ONLY_ACTIVE_PATHS).unwrap();
    let (stored, active) = (database.placements().unwrap(), now.placements().unwrap());
    assert_eq!(stored.len(), active.len());
    for (a, b) in active.iter().zip(&stored) {
        assert_eq!(a.difference(b), None);
        assert!(a.is_stored_as(b));
    }
    let flags = |config: &Config| config.active().map(|p| p.flags).collect::<Vec<_>>();
    assert_eq!(flags(&now), flags(&database));
}
