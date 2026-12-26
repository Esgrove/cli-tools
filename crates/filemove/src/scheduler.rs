//! Deciding which waiting job may start, from the drives that the jobs use.
//!
//! [`Scheduler`] is pure logic over [`JobDrives`] and knows nothing about files or threads.
//! Its owner adds jobs, asks [`Scheduler::start_ready`] after every change, and removes the jobs that end.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;

use cli_tools_common::DriveId;
use serde::{Deserialize, Serialize};

use crate::drives::{DriveLimits, DriveSlot, JobDrives};
use crate::job::JobId;

/// The queue of jobs in their order.
#[derive(Debug)]
pub struct Scheduler {
    /// Number of jobs that run at once across all drives.
    max_jobs: NonZeroUsize,
    /// Waiting and running jobs, the first ones start first.
    jobs: Vec<ScheduledJob>,
}

/// One job in the queue.
#[derive(Debug)]
struct ScheduledJob {
    /// Its number.
    id: JobId,
    /// The drives it uses, or `None` while they are being found.
    drives: Option<JobDrives>,
    /// Whether the user keeps it from starting.
    is_held: bool,
    /// Whether it runs.
    is_running: bool,
    /// Whether it starts without a free slot.
    is_forced: bool,
}

/// One direction of a drive. Both directions are the same slot when the drive shares them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SlotKey<'a> {
    /// The hardware.
    id: &'a DriveId,
    /// The direction.
    direction: Direction,
}

/// The slots of the drives while the queue is evaluated from top to bottom.
struct SlotTable<'a> {
    /// The limits of each drive, the strictest that any job knows for it.
    limits: HashMap<&'a DriveId, DriveLimits>,
    /// The jobs that hold each slot.
    holders: HashMap<SlotKey<'a>, Vec<JobId>>,
    /// The waiting jobs that want each slot, in the order of the queue.
    claims: HashMap<SlotKey<'a>, Vec<JobId>>,
    /// Number of running jobs that use a drive.
    running_jobs: usize,
}

/// Where a waiting job moves in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueMove {
    /// Before every other waiting job.
    Top,
    /// Before the waiting job above it.
    Up,
    /// After the waiting job below it.
    Down,
    /// Before another waiting job.
    Before(JobId),
    /// After another waiting job.
    After(JobId),
}

/// Why a job waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitReason {
    /// It needs a drive that this job uses, or that this job waits for with a higher priority.
    Job(JobId),
    /// As many jobs run as are allowed at once.
    JobLimit,
    /// Its drives are being found.
    Drives,
    /// The user holds it.
    Held,
}

/// How a job uses a drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Direction {
    /// It reads.
    Read,
    /// It writes.
    Write,
    /// Either, on a drive where that makes no difference.
    Shared,
}

impl Scheduler {
    /// Create an empty queue.
    #[must_use]
    pub const fn new(max_jobs: NonZeroUsize) -> Self {
        Self {
            max_jobs,
            jobs: Vec::new(),
        }
    }

    /// Change how many jobs run at once. The ones that run already are not stopped.
    pub const fn set_max_jobs(&mut self, max_jobs: NonZeroUsize) {
        self.max_jobs = max_jobs;
    }

    /// Add a job at the end of the queue.
    ///
    /// Without its drives it keeps its place and starts after [`Self::set_drives`].
    /// The jobs below it do not wait for that, since an offline share can take long to answer.
    pub fn add(&mut self, id: JobId, drives: Option<JobDrives>) {
        self.jobs.push(ScheduledJob {
            id,
            drives,
            is_held: false,
            is_running: false,
            is_forced: false,
        });
    }

    /// Tell which drives a job uses.
    pub fn set_drives(&mut self, id: JobId, drives: JobDrives) {
        if let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) {
            job.drives = Some(drives);
        }
    }

    /// Keep a waiting job from starting, or let it start again, and return whether there is such a job.
    ///
    /// The jobs below a held job do not wait for it.
    pub fn set_held(&mut self, id: JobId, is_held: bool) -> bool {
        let job = self.jobs.iter_mut().find(|job| job.id == id && !job.is_running);
        job.map(|job| job.is_held = is_held).is_some()
    }

    /// Remove a job that ended or was cancelled.
    pub fn remove(&mut self, id: JobId) {
        self.jobs.retain(|job| job.id != id);
    }

    /// Start every job that may start now, and return them in order.
    pub fn start_ready(&mut self) -> Vec<JobId> {
        let ready: HashSet<JobId> = self
            .evaluate()
            .into_iter()
            .filter(|(_, reason)| reason.is_none())
            .map(|(id, _)| id)
            .collect();
        let mut started = Vec::new();
        for job in &mut self.jobs {
            if ready.contains(&job.id) {
                job.is_running = true;
                started.push(job.id);
            }
        }
        started
    }

    /// Let a waiting job start without a free slot, also when it is held, and return whether there is such a job.
    pub fn force(&mut self, id: JobId) -> bool {
        let job = self.jobs.iter_mut().find(|job| job.id == id && !job.is_running);
        job.map(|job| {
            job.is_forced = true;
            job.is_held = false;
        })
        .is_some()
    }

    /// Move a waiting job among the other waiting jobs, and return whether the order changed.
    ///
    /// Running jobs keep their places and cannot be moved.
    pub fn reorder(&mut self, id: JobId, queue_move: QueueMove) -> bool {
        let places: Vec<usize> = (0..self.jobs.len())
            .filter(|index| self.jobs.get(*index).is_some_and(|job| !job.is_running))
            .collect();
        let mut waiting: Vec<JobId> = places
            .iter()
            .filter_map(|index| self.jobs.get(*index))
            .map(|job| job.id)
            .collect();
        let position_of = |id: JobId| waiting.iter().position(|waiting| *waiting == id);
        let Some(from) = position_of(id) else {
            return false;
        };
        // Taking the job out shifts the positions behind it.
        let shifted = |position: usize| if position > from { position - 1 } else { position };
        let to = match queue_move {
            QueueMove::Top => Some(0),
            QueueMove::Up => Some(from.saturating_sub(1)),
            QueueMove::Down => Some((from + 1).min(waiting.len() - 1)),
            QueueMove::Before(other) => position_of(other).map(shifted),
            QueueMove::After(other) if other == id => None,
            QueueMove::After(other) => position_of(other).map(|position| shifted(position) + 1),
        };
        let Some(to) = to.filter(|to| *to != from) else {
            return false;
        };
        let moved = waiting.remove(from);
        waiting.insert(to, moved);

        let rank: HashMap<JobId, usize> = waiting.into_iter().zip(places).collect();
        let mut positions: Vec<(usize, ScheduledJob)> = std::mem::take(&mut self.jobs)
            .into_iter()
            .enumerate()
            .map(|(index, job)| (rank.get(&job.id).copied().unwrap_or(index), job))
            .collect();
        positions.sort_by_key(|(position, _)| *position);
        self.jobs = positions.into_iter().map(|(_, job)| job).collect();
        true
    }

    /// Every job in its order.
    #[must_use]
    pub fn order(&self) -> Vec<JobId> {
        self.jobs.iter().map(|job| job.id).collect()
    }

    /// The jobs that would not start now, and why.
    #[must_use]
    pub fn wait_reasons(&self) -> HashMap<JobId, WaitReason> {
        self.evaluate()
            .into_iter()
            .filter_map(|(id, reason)| Some((id, reason?)))
            .collect()
    }

    /// Go through the queue, and find for each waiting job what keeps it from starting, if anything does.
    fn evaluate(&self) -> Vec<(JobId, Option<WaitReason>)> {
        let mut table = SlotTable::new(&self.jobs);
        let mut decisions = Vec::new();
        for job in self.jobs.iter().filter(|job| !job.is_running) {
            let early_reason = if job.is_held {
                Some(WaitReason::Held)
            } else if job.drives.is_none() {
                Some(WaitReason::Drives)
            } else {
                None
            };
            let Some(drives) = job.drives.as_ref().filter(|_| early_reason.is_none()) else {
                decisions.push((job.id, early_reason));
                continue;
            };
            let reason = if job.is_forced || *drives == JobDrives::default() {
                None
            } else if let Some(blocker) = table.blocker_of(drives) {
                Some(WaitReason::Job(blocker))
            } else {
                (table.running_jobs >= self.max_jobs.get()).then_some(WaitReason::JobLimit)
            };
            if reason.is_none() {
                table.occupy(job.id, drives);
            } else {
                table.claim(job.id, drives);
            }
            decisions.push((job.id, reason));
        }
        decisions
    }
}

impl<'a> SlotTable<'a> {
    /// Collect the slots that the running jobs hold.
    fn new(jobs: &'a [ScheduledJob]) -> Self {
        let mut limits: HashMap<&DriveId, DriveLimits> = HashMap::new();
        for DriveSlot { id, limits: own } in jobs
            .iter()
            .filter_map(|job| job.drives.as_ref())
            .flat_map(|drives| drives.reads.iter().chain(&drives.writes))
        {
            limits
                .entry(id)
                .and_modify(|limits| *limits = limits.stricter(*own))
                .or_insert(*own);
        }
        let mut table = Self {
            limits,
            holders: HashMap::new(),
            claims: HashMap::new(),
            running_jobs: 0,
        };
        for job in jobs.iter().filter(|job| job.is_running) {
            if let Some(drives) = &job.drives {
                table.occupy(job.id, drives);
            }
        }
        table
    }

    /// The slots that a job needs, each one once.
    fn slots_of(&self, drives: &'a JobDrives) -> HashSet<SlotKey<'a>> {
        let key = |id: &'a DriveId, direction| {
            let is_shared = self.limits.get(id).is_some_and(|limits| limits.is_shared);
            SlotKey {
                id,
                direction: if is_shared { Direction::Shared } else { direction },
            }
        };
        let reads = drives.reads.iter().map(|slot| key(&slot.id, Direction::Read));
        let writes = drives.writes.iter().map(|slot| key(&slot.id, Direction::Write));
        reads.chain(writes).collect()
    }

    /// Number of jobs that may hold a slot.
    fn capacity(&self, slot: &SlotKey<'_>) -> usize {
        self.limits.get(slot.id).map_or(1, |limits| {
            match slot.direction {
                Direction::Read => limits.read_jobs,
                Direction::Write => limits.write_jobs,
                Direction::Shared => limits.read_jobs.max(limits.write_jobs),
            }
            .get()
        })
    }

    /// The job to wait for, if any slot is taken or kept free for a job higher in the queue.
    fn blocker_of(&self, drives: &'a JobDrives) -> Option<JobId> {
        let slots = self.slots_of(drives);
        let holder = slots
            .iter()
            .filter_map(|slot| {
                let holders = self.holders.get(slot)?;
                (holders.len() >= self.capacity(slot)).then(|| holders.iter().min().copied())?
            })
            .min();
        holder.or_else(|| {
            slots
                .iter()
                .filter_map(|slot| {
                    let claims = self.claims.get(slot)?;
                    let holders = self.holders.get(slot).map_or(0, Vec::len);
                    (holders + claims.len() >= self.capacity(slot)).then(|| claims.first().copied())?
                })
                .min()
        })
    }

    /// Give a job its slots.
    fn occupy(&mut self, id: JobId, drives: &'a JobDrives) {
        if *drives == JobDrives::default() {
            return;
        }
        self.running_jobs += 1;
        for slot in self.slots_of(drives) {
            self.holders.entry(slot).or_default().push(id);
        }
    }

    /// Keep one of each slot free for a waiting job, so the jobs below it cannot make it wait longer.
    fn claim(&mut self, id: JobId, drives: &'a JobDrives) {
        for slot in self.slots_of(drives) {
            self.claims.entry(slot).or_default().push(id);
        }
    }
}

#[cfg(test)]
mod test_helpers {
    use super::*;
    use crate::drives::DriveType;

    /// A drive of the given type.
    pub fn slot(disk: u32, drive_type: DriveType) -> DriveSlot {
        DriveSlot {
            id: DriveId::Disk(disk),
            limits: drive_type.default_limits(),
        }
    }

    /// A job from one drive to another.
    pub fn drives(from: &DriveSlot, to: &DriveSlot) -> JobDrives {
        JobDrives {
            reads: vec![from.clone()],
            writes: vec![to.clone()],
        }
    }

    /// Job numbers from plain numbers.
    pub fn ids(numbers: &[u64]) -> Vec<JobId> {
        numbers.iter().copied().map(JobId).collect()
    }

    /// A queue with the given jobs, numbered from 1.
    pub fn queue(max_jobs: usize, jobs: &[JobDrives]) -> Scheduler {
        let mut scheduler = Scheduler::new(NonZeroUsize::new(max_jobs).unwrap());
        for (index, drives) in jobs.iter().enumerate() {
            scheduler.add(JobId(index as u64 + 1), Some(drives.clone()));
        }
        scheduler
    }
}

#[cfg(test)]
mod test_start_order {
    use super::test_helpers::*;
    use super::*;
    use crate::drives::DriveType::{Hdd, Nvme, Ssd};

    #[test]
    fn the_drive_types_decide_which_jobs_run_together() {
        let [hdd, other_hdd] = [slot(1, Hdd), slot(2, Hdd)];
        let [ssd, other_ssd] = [slot(3, Ssd), slot(4, Ssd)];
        let [nvme, other_nvme] = [slot(5, Nvme), slot(6, Nvme)];
        let cases: [(&str, Vec<JobDrives>, &[u64]); 11] = [
            (
                "two jobs out of one hdd",
                vec![drives(&hdd, &nvme), drives(&hdd, &nvme)],
                &[1],
            ),
            (
                "one job in and one job out of an hdd",
                vec![drives(&hdd, &nvme), drives(&nvme, &hdd)],
                &[1],
            ),
            (
                "one job in and one job out of an ssd",
                vec![drives(&ssd, &nvme), drives(&nvme, &ssd)],
                &[1, 2],
            ),
            (
                "a second reader of an ssd",
                vec![drives(&ssd, &nvme), drives(&ssd, &other_nvme)],
                &[1],
            ),
            (
                "several jobs between two nvme drives up to their limit",
                vec![drives(&nvme, &other_nvme); 5],
                &[1, 2, 3, 4],
            ),
            (
                "an hdd and an ssd into the same nvme",
                vec![drives(&hdd, &nvme), drives(&ssd, &nvme)],
                &[1, 2],
            ),
            (
                "a copy within one hdd blocks it",
                vec![drives(&hdd, &hdd), drives(&hdd, &nvme), drives(&other_hdd, &nvme)],
                &[1, 3],
            ),
            (
                "a copy within an ssd needs both of its slots",
                vec![drives(&ssd, &nvme), drives(&ssd, &ssd), drives(&nvme, &other_ssd)],
                &[1, 3],
            ),
            (
                "a waiting job keeps one of several slots free",
                vec![
                    drives(&hdd, &nvme),
                    drives(&hdd, &nvme),
                    drives(&other_hdd, &nvme),
                    drives(&other_nvme, &nvme),
                    drives(&other_nvme, &nvme),
                ],
                &[1, 3, 4],
            ),
            (
                "a rename starts at once",
                vec![drives(&hdd, &hdd), drives(&hdd, &hdd), JobDrives::default()],
                &[1, 3],
            ),
            (
                "a job that waits for two drives is not overtaken on either",
                vec![
                    drives(&hdd, &nvme),
                    drives(&hdd, &other_hdd),
                    drives(&nvme, &other_hdd),
                    drives(&nvme, &other_nvme),
                ],
                &[1, 4],
            ),
        ];
        for (name, jobs, expected) in cases {
            assert_eq!(queue(10, &jobs).start_ready(), ids(expected), "{name}");
        }
    }

    #[test]
    fn a_waiting_job_starts_when_its_blocker_ends() {
        let (hdd, nvme) = (slot(1, Hdd), slot(2, Nvme));
        let mut scheduler = queue(10, &[drives(&hdd, &nvme), drives(&hdd, &nvme), drives(&hdd, &nvme)]);
        assert_eq!(scheduler.start_ready(), ids(&[1]));
        assert_eq!(scheduler.start_ready(), ids(&[]));
        scheduler.remove(JobId(1));
        assert_eq!(scheduler.start_ready(), ids(&[2]));
        assert_eq!(scheduler.order(), ids(&[2, 3]));
    }

    #[test]
    fn the_global_limit_counts_jobs_but_not_renames() {
        let jobs: Vec<JobDrives> = (0..6)
            .map(|index| drives(&slot(index * 2, Hdd), &slot(index * 2 + 1, Hdd)))
            .chain([JobDrives::default()])
            .collect();
        let mut scheduler = queue(2, &jobs);
        assert_eq!(scheduler.start_ready(), ids(&[1, 2, 7]));
        assert_eq!(scheduler.wait_reasons().get(&JobId(3)), Some(&WaitReason::JobLimit));
        scheduler.remove(JobId(7));
        assert_eq!(scheduler.start_ready(), ids(&[]));
        scheduler.remove(JobId(1));
        assert_eq!(scheduler.start_ready(), ids(&[3]));
    }

    #[test]
    fn the_slower_type_applies_to_one_disk_with_two_types() {
        let target = slot(9, Nvme);
        let jobs = [drives(&slot(1, Nvme), &target), drives(&slot(1, Hdd), &target)];
        assert_eq!(queue(10, &jobs).start_ready(), ids(&[1]));
    }

    #[test]
    fn waiting_jobs_name_who_they_wait_for() {
        let [hdd, other_hdd, nvme] = [slot(1, Hdd), slot(2, Hdd), slot(3, Nvme)];
        let mut scheduler = queue(
            10,
            &[drives(&hdd, &nvme), drives(&hdd, &other_hdd), drives(&nvme, &other_hdd)],
        );
        scheduler.start_ready();
        assert_eq!(
            scheduler.wait_reasons(),
            HashMap::from([
                (JobId(2), WaitReason::Job(JobId(1))),
                // The drive is free, but the second job waits for it with a higher priority.
                (JobId(3), WaitReason::Job(JobId(2))),
            ])
        );
    }

    #[test]
    fn a_forced_job_starts_without_a_free_slot_and_then_holds_it() {
        let (hdd, nvme) = (slot(1, Hdd), slot(2, Nvme));
        let mut scheduler = queue(1, &vec![drives(&hdd, &nvme); 3]);
        scheduler.start_ready();
        assert!(scheduler.force(JobId(3)));
        assert!(!scheduler.force(JobId(1)), "a running job cannot be forced");
        assert!(!scheduler.force(JobId(9)));
        assert_eq!(scheduler.start_ready(), ids(&[3]));
        scheduler.remove(JobId(1));
        assert_eq!(scheduler.start_ready(), ids(&[]));
        scheduler.remove(JobId(3));
        assert_eq!(scheduler.start_ready(), ids(&[2]));
    }
}

#[cfg(test)]
mod test_reorder {
    use super::test_helpers::*;
    use super::*;
    use crate::drives::DriveType::Hdd;

    /// Five jobs on one drive, of which the first runs.
    fn five_jobs() -> Scheduler {
        let hdd = slot(1, Hdd);
        let mut scheduler = queue(10, &vec![drives(&hdd, &hdd); 5]);
        assert_eq!(scheduler.start_ready(), ids(&[1]));
        scheduler
    }

    #[test]
    fn waiting_jobs_move_and_the_running_one_keeps_its_place() {
        for (moved, queue_move, expected) in [
            (4, QueueMove::Top, [1, 4, 2, 3, 5]),
            (4, QueueMove::Up, [1, 2, 4, 3, 5]),
            (3, QueueMove::Down, [1, 2, 4, 3, 5]),
            (5, QueueMove::Before(JobId(3)), [1, 2, 5, 3, 4]),
            (2, QueueMove::Before(JobId(5)), [1, 3, 4, 2, 5]),
            (5, QueueMove::After(JobId(2)), [1, 2, 5, 3, 4]),
            (2, QueueMove::After(JobId(5)), [1, 3, 4, 5, 2]),
        ] {
            let mut scheduler = five_jobs();
            assert!(scheduler.reorder(JobId(moved), queue_move), "{moved} {queue_move:?}");
            assert_eq!(scheduler.order(), ids(&expected), "{moved} {queue_move:?}");
        }
    }

    #[test]
    fn moves_without_an_effect_change_nothing() {
        for (moved, queue_move) in [
            (1, QueueMove::Down),
            (9, QueueMove::Top),
            (2, QueueMove::Top),
            (2, QueueMove::Up),
            (5, QueueMove::Down),
            (3, QueueMove::Before(JobId(3))),
            (3, QueueMove::Before(JobId(4))),
            (3, QueueMove::After(JobId(3))),
            (3, QueueMove::After(JobId(2))),
            (3, QueueMove::Before(JobId(1))),
        ] {
            let mut scheduler = five_jobs();
            assert!(!scheduler.reorder(JobId(moved), queue_move), "{moved} {queue_move:?}");
            assert_eq!(scheduler.order(), ids(&[1, 2, 3, 4, 5]));
        }
    }

    #[test]
    fn a_new_order_changes_who_starts_next() {
        let mut scheduler = five_jobs();
        scheduler.reorder(JobId(5), QueueMove::Top);
        assert_eq!(
            scheduler.wait_reasons().get(&JobId(5)),
            Some(&WaitReason::Job(JobId(1)))
        );
        scheduler.remove(JobId(1));
        assert_eq!(scheduler.start_ready(), ids(&[5]));
    }
}

#[cfg(test)]
mod test_scheduler_properties {
    use proptest::prelude::*;

    use super::test_helpers::*;
    use super::*;
    use crate::drives::DriveType;

    /// The types of the drives that the generated jobs use.
    const TYPES: [DriveType; 5] = [
        DriveType::Hdd,
        DriveType::Hdd,
        DriveType::Ssd,
        DriveType::Ssd,
        DriveType::Nvme,
    ];

    /// Jobs between the drives of [`TYPES`].
    fn jobs() -> impl Strategy<Value = Vec<JobDrives>> {
        let drive = |index: usize| slot(index as u32, TYPES[index]);
        let job = (0..TYPES.len(), 0..TYPES.len()).prop_map(move |(from, to)| drives(&drive(from), &drive(to)));
        proptest::collection::vec(job, 1..15)
    }

    /// Whether two jobs compete for a slot that only one of them can hold.
    fn compete(left: &JobDrives, right: &JobDrives) -> bool {
        let is_single = |slot: &DriveSlot| slot.limits.read_jobs == NonZeroUsize::MIN;
        let uses =
            |slots: &[DriveSlot], other: &[DriveSlot]| slots.iter().any(|slot| is_single(slot) && other.contains(slot));
        let shares = |left: &[DriveSlot], right: &[DriveSlot]| {
            left.iter().any(|slot| slot.limits.is_shared && right.contains(slot))
        };
        uses(&left.reads, &right.reads)
            || uses(&left.writes, &right.writes)
            || shares(&left.reads, &right.writes)
            || shares(&left.writes, &right.reads)
    }

    proptest! {
        /// Jobs end in any order, and at every moment the limits hold and no job overtook a competitor above it.
        #[test]
        fn property_limits_hold_and_every_job_runs_in_turn(
            jobs in jobs(),
            max_jobs in 1..6_usize,
            endings in proptest::collection::vec(any::<prop::sample::Index>(), 15),
        ) {
            let mut scheduler = queue(max_jobs, &jobs);
            let drives_of = |id: &JobId| &jobs[id.0 as usize - 1];
            let mut running: Vec<JobId> = Vec::new();
            let mut finished = 0;
            for ending in endings.iter().take(jobs.len()) {
                let started = scheduler.start_ready();
                let reasons = scheduler.wait_reasons();
                for id in &started {
                    for waiting in reasons.keys().filter(|waiting| *waiting < id) {
                        prop_assert!(!compete(drives_of(waiting), drives_of(id)), "{id} overtook {waiting}");
                    }
                }
                running.extend(started);
                prop_assert!(running.len() <= max_jobs);
                for (index, drive_type) in TYPES.iter().enumerate() {
                    let limits = drive_type.default_limits();
                    let drive = slot(index as u32, *drive_type);
                    let count = |uses: &dyn Fn(&JobDrives) -> bool| running.iter().filter(|id| uses(drives_of(id))).count();
                    let reads = count(&|job| job.reads.contains(&drive));
                    let writes = count(&|job| job.writes.contains(&drive));
                    let either = count(&|job| job.reads.contains(&drive) || job.writes.contains(&drive));
                    prop_assert!(reads <= limits.read_jobs.get());
                    prop_assert!(writes <= limits.write_jobs.get());
                    prop_assert!(!limits.is_shared || either <= 1);
                }
                // Something always runs, so the queue never gets stuck.
                prop_assert!(!running.is_empty());
                let ended = running.remove(ending.index(running.len()));
                scheduler.remove(ended);
                finished += 1;
            }
            prop_assert_eq!(finished, jobs.len());
            prop_assert!(scheduler.order().is_empty());
        }
    }
}

#[cfg(test)]
mod test_jobs_that_cannot_start {
    use super::test_helpers::*;
    use super::*;
    use crate::drives::DriveType::Hdd;

    #[test]
    fn a_held_job_keeps_its_place_and_holds_nobody_up() {
        let job = drives(&slot(1, Hdd), &slot(2, Hdd));
        let mut scheduler = queue(4, &[job.clone(), job]);
        assert!(scheduler.set_held(JobId(1), true));
        assert_eq!(scheduler.start_ready(), ids(&[2]));
        assert_eq!(scheduler.wait_reasons()[&JobId(1)], WaitReason::Held);
        assert!(!scheduler.set_held(JobId(2), true));

        assert!(scheduler.set_held(JobId(1), false));
        assert_eq!(scheduler.wait_reasons()[&JobId(1)], WaitReason::Job(JobId(2)));
        scheduler.set_held(JobId(1), true);
        assert!(scheduler.force(JobId(1)));
        assert_eq!(scheduler.start_ready(), ids(&[1]));
    }

    #[test]
    fn a_job_keeps_its_place_while_its_drives_are_found() {
        let job = drives(&slot(1, Hdd), &slot(2, Hdd));
        let mut scheduler = queue(4, std::slice::from_ref(&job));
        scheduler.add(JobId(2), None);
        scheduler.add(JobId(3), Some(job.clone()));
        assert_eq!(scheduler.start_ready(), ids(&[1]));
        assert_eq!(scheduler.wait_reasons()[&JobId(2)], WaitReason::Drives);
        assert_eq!(scheduler.wait_reasons()[&JobId(3)], WaitReason::Job(JobId(1)));

        scheduler.set_drives(JobId(2), job);
        scheduler.remove(JobId(1));
        assert_eq!(scheduler.start_ready(), ids(&[2]));
    }

    #[test]
    fn a_forced_job_waits_for_its_drives() {
        let mut scheduler = queue(1, &[]);
        scheduler.add(JobId(1), None);
        assert!(scheduler.force(JobId(1)));
        assert_eq!(scheduler.start_ready(), ids(&[]));
        scheduler.set_drives(JobId(1), drives(&slot(1, Hdd), &slot(2, Hdd)));
        assert_eq!(scheduler.start_ready(), ids(&[1]));
    }
}
