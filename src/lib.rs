#![no_std]
#![warn(
    clippy::complexity,
    clippy::correctness,
    clippy::perf,
    clippy::style,
    clippy::undocumented_unsafe_blocks,
    rust_2018_idioms
)]

use asr::{
    file_format::pe,
    future::{next_tick, retry},
    settings::{gui::Title, Gui},
    string::ArrayCString,
    time::Duration,
    timer::{self, TimerState},
    watcher::Watcher,
    PointerSize, Process,
};
use bytemuck::{CheckedBitPattern, Zeroable};

use crate::unreal::UnrealPointer;
mod unreal;

asr::panic_handler!();
asr::async_main!(stable);

async fn main() {
    asr::set_tick_rate(240.0);
    let mut settings = Settings::register();

    loop {
        // Hook to the target process
        let (process_name, process) = retry(|| {
            PROCESS_NAMES
                .iter()
                .find_map(|&name| Some((name, Process::attach(name)?)))
        })
        .await;

        process
            .until_closes(async {
                // Once the target has been found and attached to, set up some default watchers
                let mut watchers = Watchers::default();

                // Perform memory scanning to look for the addresses we need
                let memory = Memory::init(&process, process_name).await;

                loop {
                    // Splitting logic. Adapted from OG LiveSplit:
                    // Order of execution
                    // 1. update() will always be run first. There are no conditions on the execution of this action.
                    // 2. If the timer is currently either running or paused, then the isLoading, gameTime, and reset actions will be run.
                    // 3. If reset does not return true, then the split action will be run.
                    // 4. If the timer is currently not running (and not paused), then the start action will be run.
                    settings.update();
                    update_loop(&process, &memory, &mut watchers);

                    if [TimerState::Running, TimerState::Paused].contains(&timer::state()) {
                        match is_loading(&watchers, &settings) {
                            Some(true) => timer::pause_game_time(),
                            Some(false) => timer::resume_game_time(),
                            _ => (),
                        }

                        match game_time(&watchers, &settings, &memory) {
                            Some(x) => timer::set_game_time(x),
                            _ => (),
                        }

                        match reset(&watchers, &settings) {
                            true => timer::reset(),
                            _ => match split(&watchers, &settings) {
                                true => timer::split(),
                                _ => (),
                            },
                        }
                    }

                    if timer::state().eq(&TimerState::NotRunning) && start(&watchers, &settings) {
                        timer::start();
                        timer::pause_game_time();

                        match is_loading(&watchers, &settings) {
                            Some(true) => timer::pause_game_time(),
                            Some(false) => timer::resume_game_time(),
                            _ => (),
                        }
                    }

                    next_tick().await;
                }
            })
            .await;
    }
}

#[derive(Gui)]
struct Settings {
    /// General settings
    _general: Title,
    /*
    #[default = true]
    /// Auto start
    start: bool,
    */
    #[default = true]
    /// Auto split
    split: bool,
    // Timing method
    //timing_method: TimingMethod,
}

/*
#[derive(Gui, Copy, Clone, PartialEq, Eq)]
enum TimingMethod {
    /// In-game time
    GameTime,
    /// Loadless time
    LoadLess,
}
*/

#[derive(Default)]
struct Watchers {
    accumulated_igt: Duration,
    world: Watcher<World>,
    is_loading: Watcher<bool>,
    race_status: Watcher<RaceStatus>,
    igt: Watcher<Duration>,
    livesplit_timer_state: Watcher<TimerState>,
}

struct Memory {
    unreal_module: unreal::Module,
    race_info: UnrealPointer<8>,
    load_progress: UnrealPointer<8>,
}

impl Memory {
    async fn init(game: &Process, main_module_name: &str) -> Self {
        let main_module_base = retry(|| game.get_module_address(main_module_name)).await;

        // Ensure we're running a 64-bit game
        // This will lock the async if the game isn't 32-bit, preventing the rest of the code from running
        let _ = retry(|| {
            pe::MachineType::read(game, main_module_base)
                .and_then(|val| val.pointer_size())
                .filter(|&val| val == PointerSize::Bit64)
        })
        .await;

        let module = unreal::Module::wait_attach(game, main_module_base).await;

        let race_info = UnrealPointer::<8>::new(
            module.g_engine(),
            &[
                "GameViewport",
                "World",
                "PersistentLevel",
                "0xA0",
                "0x68",
                "RaceInfoNotifier",
                "LastRaceInfoObject",
                "RaceTime",
            ],
        );

        let load_progress = UnrealPointer::<8>::new(
            module.g_engine(),
            &[
                "GameViewport",
                "World",
                "PersistentLevel",
                "0xA0",
                "0x68",
                "LoadingWidgetRef",
                "WBP_System_Loading",
                "LoadingGaugeNowState",
            ],
        );

        Self {
            unreal_module: module,
            race_info,
            load_progress,
        }
    }
}

fn update_loop(game: &Process, addresses: &Memory, watchers: &mut Watchers) {
    // LiveSplit's timer state, defined inside a watcher in order to define some actions when the timer starts or resets
    let timer_state = watchers
        .livesplit_timer_state
        .update_infallible(timer::state());

    let world = match addresses
        .unreal_module
        .get_g_world_uobject(game)
        .and_then(|val| val.get_fname::<25>(game, &addresses.unreal_module).ok())
    {
        Some(name) => World::from(name).unwrap_or(World::PL_Menu),
        None => watchers
            .world
            .pair
            .map(|val| val.current)
            .unwrap_or(World::None),
    };

    let world = watchers.world.update_infallible(world);

    watchers.is_loading.update_infallible({
        if world.current == World::PL_Menu {
            false
        } else {
            world.current == World::None
                || world.current == World::PL_PreRace
                || addresses
                    .load_progress
                    .deref::<u8>(game, &addresses.unreal_module)
                    .is_none_or(|val| val != 5)
        }
    });

    let race_info = addresses
        .race_info
        .deref::<RaceInfo>(game, &addresses.unreal_module);

    let race_status = watchers.race_status.update_infallible({
        if let Some(race_info) = race_info {
            RaceStatus::from(race_info.race_status).unwrap_or_else(|| RaceStatus::Idle)
        } else {
            watchers
                .race_status
                .pair
                .map(|val| val.current)
                .unwrap_or(RaceStatus::Idle)
        }
    });

    let igt = watchers.igt.update_infallible({
        if timer_state.current == TimerState::NotRunning {
            Duration::ZERO
        } else if let Some(race_info) = race_info {
            if race_status.current != RaceStatus::OnRace {
                Duration::ZERO
            } else {
                Duration::milliseconds(
                    race_info.minute_part as i64 * 60000
                        + race_info.second_part as i64 * 1000
                        + race_info.millimeter_second_part as i64,
                )
                //Duration::seconds_f32(race_info.race_time)
            }
        } else {
            watchers.igt.pair.map(|val| val.current).unwrap_or_default()
        }
    });

    if igt.changed_to(&Duration::ZERO) {
        watchers.accumulated_igt += igt.old;
    }

    if timer_state.changed_to(&TimerState::NotRunning) {
        watchers.accumulated_igt = Duration::ZERO;
    }
}

fn start(_watchers: &Watchers, _settings: &Settings) -> bool {
    false
    /*
    settings.start
        && watchers
            .world
            .pair
            .is_some_and(|val| val.changed_from_to(&World::PL_Menu, &World::PL_PreRace))
            */
}

fn split(watchers: &Watchers, settings: &Settings) -> bool {
    settings.split
        && watchers
            .race_status
            .pair
            .is_some_and(|val| val.changed_to(&RaceStatus::Finish))
}

fn reset(_watchers: &Watchers, _settings: &Settings) -> bool {
    false
}

fn is_loading(_watchers: &Watchers, _settings: &Settings) -> Option<bool> {
    // match _settings.timing_method {
    //     TimingMethod::LoadLess => _watchers.is_loading.pair.map(|val| val.current),
    //     TimingMethod::GameTime => Some(true),
    // }
    Some(true)
}

fn game_time(watchers: &Watchers, _settings: &Settings, _addresses: &Memory) -> Option<Duration> {
    // match _settings.timing_method {
    // TimingMethod::GameTime =>
    watchers
        .igt
        .pair
        .map(|val| val.current + watchers.accumulated_igt)
    // TimingMethod::LoadLess => None,
    //}
}

#[repr(C)]
#[derive(Copy, Clone, CheckedBitPattern, Zeroable)]
struct RaceInfo {
    race_time: f32,
    minute_part: u32,
    second_part: u32,
    millimeter_second_part: u32,
    is_race_state_countdown: u8,
    is_race_state_on_race: u8,
    is_race_state_finish: u8,
    _padding2: [u8; 0x9],
    race_status: u8,
}

const PROCESS_NAMES: &[&str] = &[
    "SonicRacingCrossWorldsSteam.exe",
    "SonicRacingCrossWorldsEpic.exe",
];

#[derive(Copy, Clone, PartialEq, Eq, Debug, Hash)]
#[allow(non_camel_case_types)]
enum World {
    PL_Menu,
    PL_PreRace,
    PL_Race,
    None,
}

impl World {
    fn from<const N: usize>(value: ArrayCString<N>) -> Option<Self> {
        match value.validate_utf8() {
            Ok("PL_Menu") => Some(World::PL_Menu),
            Ok("PL_PreRace") => Some(World::PL_PreRace),
            Ok("PL_Race") => Some(World::PL_Race),
            Ok("None") => Some(World::None),
            _ => None,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug, Hash)]
enum RaceStatus {
    Idle,
    Countdown,
    OnRace,
    Finish,
    Exit,
}

impl RaceStatus {
    fn from(value: u8) -> Option<Self> {
        match value {
            0 => Some(RaceStatus::Idle),
            1 => Some(RaceStatus::Countdown),
            2 => Some(RaceStatus::OnRace),
            3 => Some(RaceStatus::Finish),
            4 => Some(RaceStatus::Exit),
            _ => None,
        }
    }
}

/*
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
enum SpeedClass {
    Normal,
    Fast,
    Sonic,
    SuperSonic,
}

impl SpeedClass {
    fn from(value: u8) -> Option<Self> {
        match value {
            0 => Some(SpeedClass::Normal),
            1 => Some(SpeedClass::Fast),
            2 => Some(SpeedClass::Sonic),
            3 => Some(SpeedClass::SuperSonic),
            _ => None,
        }
    }
}
*/
