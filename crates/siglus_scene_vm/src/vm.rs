//! Scene VM

    #[cfg(test)]
mod collection_tests;
mod early_save;
mod indexed_save;
mod native_proc;
#[cfg(test)]
mod perf_tests;
mod short_save;
use crate::original_save::NativeLocalLayout;

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use crate::elm_code;
use crate::runtime::forms::codes;
use crate::runtime::globals::{
    ObjectFrameActionState, PendingButtonAction, PendingButtonActionKind, PendingFrameActionFinish,
};
use crate::runtime::{
    self, CommandContext, RuntimeLoadRequest, RuntimeSaveKind, RuntimeSaveRequest, Value, constants,
};
use crate::scene_stream::SceneStream;
use siglus_assets::scene_pck::{ScenePck, ScenePckDecodeOptions};

const CD_NONE: u8 = constants::cd::NONE;
const CD_NL: u8 = constants::cd::NL;

/// Serialized size of the newest `C_tnm_local_data_pod` layout.
const LOCAL_POD_LAYOUT_SIZE: usize = 356;
thread_local! {
    /// Reusable element-chain buffer for the hot property path (mirrors the
    /// original engine reusing one fixed S_element storage per call).
    static ELM_SCRATCH: std::cell::RefCell<Vec<i32>> = const { std::cell::RefCell::new(Vec::new()) };
}

const CD_PUSH: u8 = constants::cd::PUSH;
const CD_POP: u8 = constants::cd::POP;
const CD_COPY: u8 = constants::cd::COPY;
const CD_PROPERTY: u8 = constants::cd::PROPERTY;
const CD_COPY_ELM: u8 = constants::cd::COPY_ELM;
const CD_DEC_PROP: u8 = constants::cd::DEC_PROP;
const CD_ELM_POINT: u8 = constants::cd::ELM_POINT;
const CD_ARG: u8 = constants::cd::ARG;

const CD_GOTO: u8 = constants::cd::GOTO;
const CD_GOTO_TRUE: u8 = constants::cd::GOTO_TRUE;
const CD_GOTO_FALSE: u8 = constants::cd::GOTO_FALSE;
const CD_GOSUB: u8 = constants::cd::GOSUB;
const CD_GOSUBSTR: u8 = constants::cd::GOSUBSTR;
const CD_RETURN: u8 = constants::cd::RETURN;
const CD_EOF: u8 = constants::cd::EOF;

const CD_ASSIGN: u8 = constants::cd::ASSIGN;
const CD_OPERATE_1: u8 = constants::cd::OPERATE_1;
const CD_OPERATE_2: u8 = constants::cd::OPERATE_2;

const CD_COMMAND: u8 = constants::cd::COMMAND;
const CD_TEXT: u8 = constants::cd::TEXT;
const CD_NAME: u8 = constants::cd::NAME;
const CD_SEL_BLOCK_START: u8 = constants::cd::SEL_BLOCK_START;
const CD_SEL_BLOCK_END: u8 = constants::cd::SEL_BLOCK_END;

const OP_PLUS: u8 = constants::op::PLUS;
const OP_MINUS: u8 = constants::op::MINUS;
const OP_MULTIPLE: u8 = constants::op::MULTIPLE;
const OP_DIVIDE: u8 = constants::op::DIVIDE;
const OP_AMARI: u8 = constants::op::AMARI;

const OP_EQUAL: u8 = constants::op::EQUAL;
const OP_NOT_EQUAL: u8 = constants::op::NOT_EQUAL;
const OP_GREATER: u8 = constants::op::GREATER;
const OP_GREATER_EQUAL: u8 = constants::op::GREATER_EQUAL;
const OP_LESS: u8 = constants::op::LESS;
const OP_LESS_EQUAL: u8 = constants::op::LESS_EQUAL;

const OP_LOGICAL_AND: u8 = constants::op::LOGICAL_AND;
const OP_LOGICAL_OR: u8 = constants::op::LOGICAL_OR;

const OP_TILDE: u8 = constants::op::TILDE;
const OP_AND: u8 = constants::op::AND;
const OP_OR: u8 = constants::op::OR;
const OP_HAT: u8 = constants::op::HAT;
const OP_SL: u8 = constants::op::SL;
const OP_SR: u8 = constants::op::SR;
const OP_SR3: u8 = constants::op::SR3;

// C++ initializes cur_call.L / cur_call.K from Gameexe CALL_FLAG.CNT (default 50).

// -----------------------------------------------------------------------------
// VM configuration (form codes are game-specific, so keep them injectable)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct VmConfig {
    pub fm_void: i32,
    pub fm_int: i32,
    pub fm_str: i32,
    pub fm_label: i32,
    pub fm_list: i32,
    pub fm_intlist: i32,
    pub fm_strlist: i32,
    pub max_steps: u64,
}

impl VmConfig {
    pub fn from_env() -> Self {
        fn env_u64(key: &str, default: u64) -> u64 {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(default)
        }

        Self {
            fm_void: constants::fm::VOID,
            fm_int: constants::fm::INT,
            fm_str: constants::fm::STR,
            fm_label: constants::fm::LABEL,
            fm_list: constants::fm::LIST,
            fm_intlist: constants::fm::INTLIST,
            fm_strlist: constants::fm::STRLIST,
            max_steps: env_u64("SIGLUS_VM_MAX_STEPS", 0),
        }
    }
}

#[derive(Debug, Clone)]
struct CallProp {
    prop_id: i32,
    form: i32,
    decl_size: usize,
    element: Vec<i32>,
    value: CallPropValue,
}

#[derive(Debug, Clone)]
enum CallPropValue {
    Int(i32),
    Str(String),
    Element(Vec<i32>),
    IntList(Vec<i32>),
    StrList(Vec<String>),
}

#[derive(Debug, Clone)]
struct CallFrame {
    return_pc: usize,
    // C_elm_call::m_call_save identifies the lexer state owned by this frame.
    // It is also the only scene-boundary metadata available in the original
    // save format.
    return_scene_no: Option<usize>,
    return_scene_name: Option<String>,
    return_line_no: i32,
    ret_form: i32,
    return_override: Option<(usize, i32)>,
    excall_proc: bool,
    frame_action_proc: bool,
    arg_cnt: usize,
    delayed_ret_form: Option<i32>,
    user_props: Vec<CallProp>,
    int_args: Vec<i32>,
    str_args: Vec<String>,
}

#[derive(Debug, Clone)]
struct UserPropCell {
    form: i32,
    int_value: i32,
    str_value: String,
    element: Vec<i32>,
    int_list: Vec<i32>,
    str_list: Vec<String>,
    list_items: Vec<UserPropCell>,
}

impl UserPropCell {
    fn new(form: i32, element: Vec<i32>) -> Self {
        Self {
            form,
            int_value: 0,
            str_value: String::new(),
            element,
            int_list: Vec::new(),
            str_list: Vec::new(),
            list_items: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct SceneExecFrame<'a> {
    stream: SceneStream<'a>,
    user_cmd_names: Arc<std::collections::HashMap<u32, String>>,
    call_cmd_names: Arc<std::collections::HashMap<u32, String>>,
    int_stack: Vec<i32>,
    str_stack: Vec<String>,
    element_points: Vec<usize>,
    call_stack: Vec<CallFrame>,
    gosub_return_stack: Vec<(usize, i32)>,
    user_props: BTreeMap<u16, UserPropCell>,
    current_scene_no: Option<usize>,
    current_scene_name: Option<String>,
    current_line_no: i32,
    ret_form: i32,
    excall_proc: bool,
    frame_hook_proc: bool,
}

#[derive(Debug, Clone)]
struct ResolvedUserCommand {
    encoded_no: usize,
    name: String,
    target_scene_no: usize,
    target_offset: usize,
    include_command: bool,
}

fn siglus_name_eq(lhs: &str, rhs: &str) -> bool {
    lhs.eq_ignore_ascii_case(rhs)
}

fn canonical_farcall_return_pcs(
    code: &[u8],
    int_form: i32,
    str_form: i32,
    global_farcall_id: i32,
    mut matches_scene: impl FnMut(usize) -> bool,
) -> Vec<(usize, i32)> {
    // The compiler's one-argument `farcall("scene")` sequence is fixed-width:
    // ELM_POINT, GLOBAL.FARCALL, the scene string, then COMMAND. Older Rust
    // saves could lose only the caller PC; recognizing this exact sequence
    // lets those saves resume after a unique call without guessing at general
    // bytecode or executing the caller again.
    const SEQUENCE_LEN: usize = 40;
    let read_i32 = |offset: usize| {
        i32::from_le_bytes(
            code[offset..offset + 4]
                .try_into()
                .expect("checked sequence"),
        )
    };
    let mut matches = Vec::new();
    if code.len() < SEQUENCE_LEN {
        return matches;
    }
    for start in 0..=code.len() - SEQUENCE_LEN {
        if code[start] != CD_ELM_POINT
            || code[start + 1] != CD_PUSH
            || read_i32(start + 2) != int_form
            || read_i32(start + 6) != global_farcall_id
            || code[start + 10] != CD_PUSH
            || read_i32(start + 11) != str_form
            || code[start + 19] != CD_COMMAND
            || read_i32(start + 24) != 1
            || read_i32(start + 28) != str_form
            || read_i32(start + 32) != 0
        {
            continue;
        }
        let string_id = read_i32(start + 15);
        if string_id >= 0 && matches_scene(string_id as usize) {
            matches.push((start + SEQUENCE_LEN, read_i32(start + 36)));
        }
    }
    matches
}

fn find_named_index(names: &std::collections::HashMap<u32, String>, target: &str) -> Option<usize> {
    names.iter().find_map(|(no, name)| {
        if siglus_name_eq(name, target) {
            Some(*no as usize)
        } else {
            None
        }
    })
}

fn resolve_named_user_command_number(
    include_names: &std::collections::HashMap<u32, String>,
    local_names: &std::collections::HashMap<u32, String>,
    include_count: usize,
    target: &str,
) -> Option<(usize, bool)> {
    if let Some(no) = find_named_index(include_names, target) {
        return Some((no, true));
    }
    find_named_index(local_names, target).map(|no| (include_count + no, false))
}

#[derive(Debug, Clone)]
struct InterpreterExecState<'a> {
    stream: SceneStream<'a>,
    user_cmd_names: Arc<std::collections::HashMap<u32, String>>,
    call_cmd_names: Arc<std::collections::HashMap<u32, String>>,
    int_stack: Vec<i32>,
    str_stack: Vec<String>,
    element_points: Vec<usize>,
    call_stack: Vec<CallFrame>,
    gosub_return_stack: Vec<(usize, i32)>,
    scene_stack: Vec<SceneExecFrame<'a>>,
    current_scene_no: Option<usize>,
    current_scene_name: Option<String>,
    current_line_no: i32,
    halted: bool,
    command_stack: Option<Vec<Value>>,
}

#[derive(Debug, Clone)]
struct RuntimeDiskSnapshot {
    scene_name: String,
    scene_no: i32,
    line_no: i32,
    pc: i32,
    int_stack: Vec<i32>,
    str_stack: Vec<String>,
    element_points: Vec<usize>,
    call_stack: Vec<CallFrame>,
}

fn resize_i64_vec(mut v: Vec<i64>, n: usize) -> Vec<i64> {
    v.resize(n, 0);
    v
}

fn resize_string_vec(mut v: Vec<String>, n: usize) -> Vec<String> {
    v.resize_with(n, String::new);
    v
}

pub struct SceneVm<'a> {
    pub cfg: VmConfig,
    stream: SceneStream<'a>,

    pub ctx: CommandContext,

    // Stack model: separate int/str stacks plus element point list.
    int_stack: Vec<i32>,
    str_stack: Vec<String>,
    element_points: Vec<usize>,

    call_stack: Vec<CallFrame>,
    gosub_return_stack: Vec<(usize, i32)>,
    user_props: BTreeMap<u16, UserPropCell>,
    // Original C++ keeps one scene-property list per scene in
    // Gp_user_scn_prop_list[scene_no]. Only the active scene is projected into
    // user_props; inactive scene-local values remain resident here.
    scene_user_props: BTreeMap<usize, BTreeMap<u16, UserPropCell>>,
    scene_stack: Vec<SceneExecFrame<'a>>,
    suspended_scene_request: Option<&'static str>,
    /// Process-local copies of C++ `Gp_backlog_save->map`. These snapshots are
    /// intentionally not written into normal save files; only their S_tid is
    /// attached to message history, exactly like the original engine.
    current_scene_no: Option<usize>,
    current_scene_name: Option<String>,
    current_line_no: i32,

    pub unknown_opcodes: BTreeMap<u8, u64>,
    pub unknown_forms: BTreeMap<i32, u64>,
    // Warn-once dedup for form command chains the runtime cannot dispatch yet.
    // A hard failure here would freeze the host tick loop with no visible
    // symptom, so unhandled chains are counted and skipped instead.
    unhandled_form_chains: std::collections::HashSet<Vec<i32>>,

    steps: u64,
    halted: bool,

    // When a command triggers a VM wait (movie wait-key etc.), its return value is produced when the wait completes.
    delayed_ret_form: Option<i32>,
    script_input_synced_this_frame: bool,
    yield_safe_after_step: bool,

    user_cmd_names: Arc<std::collections::HashMap<u32, String>>,
    call_cmd_names: Arc<std::collections::HashMap<u32, String>>,

    // C++ keeps the lexer / scene package resident. Do not reload and rebuild
    // Scene.pck for frame-action callbacks or scene-local user command calls.
    scene_pck_cache: Option<ScenePck>,
    scene_stream_cache: BTreeMap<usize, SceneStream<'a>>,
}

#[derive(Debug, Clone)]
struct FrameActionWork {
    stage_idx: i64,
    obj_idx: usize,
    ch_idx: Option<usize>,
    global_form_id: Option<u32>,
    object_chain: Option<Vec<i32>>,
    frame_action_chain: Option<Vec<i32>>,
    scn_name: String,
    cmd_name: String,
    args: Vec<Value>,
    count: i64,
    end_time: i64,
}

struct SavedSound {
    bgm_regist_name: String,
    bgm_volume: u8,
    bgm_delay_time: i64,
    bgm_loop_flag: bool,
    bgm_pause_flag: bool,
    koe_volume: u8,
    pcm_volume: u8,
    pcmch: Vec<runtime::globals::PcmChPersistentState>,
    se_volume: u8,
    mov_file_name: String,
}

impl<'a> SceneVm<'a> {
    fn trace_unknown_form(&mut self, form_code: i32, site: &str) {
        *self.unknown_forms.entry(form_code).or_insert(0) += 1;
        if crate::perf_flags::is_set("SIGLUS_TRACE_UNKNOWN_FORMS") {
            eprintln!(
                "[vm unknown form] site={} form={} pc=0x{:x}",
                site,
                form_code,
                self.stream.get_prg_cntr()
            );
        }
    }

    fn configured_call_flag_count(ctx: &CommandContext) -> usize {
        ctx.tables
            .gameexe
            .as_ref()
            .and_then(|cfg| {
                cfg.get_usize("#CALL_FLAG.CNT")
                    .or_else(|| cfg.get_usize("CALL_FLAG.CNT"))
            })
            .unwrap_or(50)
            .min(256)
    }

    fn blank_call_int_args_for(ctx: &CommandContext) -> Vec<i32> {
        vec![0; Self::configured_call_flag_count(ctx)]
    }

    fn blank_call_str_args_for(ctx: &CommandContext) -> Vec<String> {
        vec![String::new(); Self::configured_call_flag_count(ctx)]
    }

    fn make_call_frame(
        &self,
        ret_form: i32,
        excall_proc: bool,
        frame_action_proc: bool,
        arg_cnt: usize,
        scratch_args: Option<(Vec<i32>, Vec<String>)>,
    ) -> CallFrame {
        let (int_args, str_args) = scratch_args.unwrap_or_else(|| {
            (
                Self::blank_call_int_args_for(&self.ctx),
                Self::blank_call_str_args_for(&self.ctx),
            )
        });
        CallFrame {
            return_pc: 0,
            return_scene_no: self.current_scene_no,
            return_scene_name: self.current_scene_name.clone(),
            return_line_no: self.current_line_no,
            ret_form,
            return_override: None,
            excall_proc,
            frame_action_proc,
            arg_cnt,
            delayed_ret_form: None,
            user_props: Vec::new(),
            int_args,
            str_args,
        }
    }

    fn shared_user_prop_count(&self) -> usize {
        self.scene_pck_cache
            .as_ref()
            .map(|pck| pck.inc_props.len())
            .unwrap_or_else(|| self.stream.header.scn_prop_cnt.max(0) as usize)
    }

    fn stash_current_scene_user_props(&mut self) {
        let Some(scene_no) = self.current_scene_no else {
            return;
        };
        let locals = match u16::try_from(self.shared_user_prop_count()) {
            Ok(first_local) => self
                .user_props
                .range(first_local..)
                .map(|(&prop_id, cell)| (prop_id, cell.clone()))
                .collect(),
            Err(_) => BTreeMap::new(),
        };
        self.scene_user_props.insert(scene_no, locals);
    }

    fn take_scene_local_user_props(&mut self) -> BTreeMap<u16, UserPropCell> {
        match u16::try_from(self.shared_user_prop_count()) {
            Ok(first_local) => self.user_props.split_off(&first_local),
            Err(_) => BTreeMap::new(),
        }
    }

    fn activate_scene_user_prop_scope(&mut self, scene_no: usize) {
        let shared_count = self.shared_user_prop_count();
        // Only the scene-local suffix changes; do not scan the shared prefix
        // for every include command/frame-action call and return.
        self.take_scene_local_user_props();
        if let Some(locals) = self.scene_user_props.remove(&scene_no) {
            for (prop_id, cell) in locals {
                if (prop_id as usize) >= shared_count {
                    self.user_props.insert(prop_id, cell);
                }
            }
        }
    }

    fn enter_cross_scene_user_prop_scope(&mut self) -> BTreeMap<u16, UserPropCell> {
        // Scene-local properties are resident per scene in the original engine.
        // Save the current active scene before exposing only shared include
        // properties to the target scene.
        self.stash_current_scene_user_props();
        // Include properties are a single shared store in Siglus, not copied
        // into each call frame. Move only the caller's scene-local entries.
        self.take_scene_local_user_props()
    }

    fn restore_cross_scene_user_prop_scope(
        &mut self,
        mut saved_user_props: BTreeMap<u16, UserPropCell>,
    ) {
        // current_scene_no still identifies the target here.
        self.stash_current_scene_user_props();

        let shared_count = self.shared_user_prop_count();
        // Older/restored call frames may still contain shared entries. The
        // live shared values take precedence over those stale snapshots.
        saved_user_props.retain(|prop_id, _| (*prop_id as usize) >= shared_count);
        self.take_scene_local_user_props();
        for (prop_id, cell) in saved_user_props {
            self.user_props.insert(prop_id, cell);
        }
    }

    fn capture_interpreter_exec_state(&mut self) -> InterpreterExecState<'a> {
        InterpreterExecState {
            stream: self.stream.clone(),
            user_cmd_names: self.user_cmd_names.clone(),
            call_cmd_names: self.call_cmd_names.clone(),
            int_stack: self.int_stack.clone(),
            str_stack: self.str_stack.clone(),
            element_points: self.element_points.clone(),
            call_stack: self.call_stack.clone(),
            gosub_return_stack: self.gosub_return_stack.clone(),
            scene_stack: self.scene_stack.clone(),
            current_scene_no: self.current_scene_no,
            current_scene_name: self.current_scene_name.clone(),
            current_line_no: self.current_line_no,
            halted: self.halted,
            // A waiting script can already have a result from the input phase.
            // Commands in the frame action use this stack as scratch space.
            command_stack: (!self.ctx.stack.is_empty()).then(|| std::mem::take(&mut self.ctx.stack)),
        }
    }

    fn restore_interpreter_exec_state(&mut self, saved: InterpreterExecState<'a>) {
        if self.current_scene_no != saved.current_scene_no {
            self.stash_current_scene_user_props();
            if let Some(scene_no) = saved.current_scene_no {
                self.activate_scene_user_prop_scope(scene_no);
            } else {
                self.take_scene_local_user_props();
            }
        }
        self.stream = saved.stream;
        self.user_cmd_names = saved.user_cmd_names;
        self.call_cmd_names = saved.call_cmd_names;
        self.int_stack = saved.int_stack;
        self.str_stack = saved.str_stack;
        self.element_points = saved.element_points;
        self.call_stack = saved.call_stack;
        self.gosub_return_stack = saved.gosub_return_stack;
        // Frame actions restore the lexer/call state, not persistent include
        // or scene properties. Rolling those back loses callback writes and
        // deep-copies every script array on every frame.
        self.scene_stack = saved.scene_stack;
        self.current_scene_no = saved.current_scene_no;
        self.current_scene_name = saved.current_scene_name;
        self.current_line_no = saved.current_line_no;
        self.halted = saved.halted;
        self.ctx.stack.clear();
        if let Some(stack) = saved.command_stack {
            self.ctx.stack = stack;
        }
        self.ctx.current_scene_no = self.current_scene_no.map(|v| v as i64);
        self.ctx.current_scene_name = self.current_scene_name.clone();
        self.ctx.current_line_no = self.current_line_no as i64;
    }

    pub fn new(stream: SceneStream<'a>, ctx: CommandContext) -> Self {
        let cfg = VmConfig::from_env();
        let user_cmd_names = stream.scn_cmd_name_map.clone();
        let base_call = CallFrame {
            return_pc: 0,
            return_scene_no: None,
            return_scene_name: None,
            return_line_no: -1,
            ret_form: cfg.fm_void,
            return_override: None,
            excall_proc: false,
            frame_action_proc: false,
            arg_cnt: 0,
            delayed_ret_form: None,
            user_props: Vec::new(),
            int_args: Self::blank_call_int_args_for(&ctx),
            str_args: Self::blank_call_str_args_for(&ctx),
        };
        Self {
            cfg,
            stream,
            ctx,
            int_stack: Vec::new(),
            str_stack: Vec::new(),
            element_points: Vec::new(),
            call_stack: vec![base_call],
            gosub_return_stack: Vec::new(),
            user_props: BTreeMap::new(),
            scene_user_props: BTreeMap::new(),
            scene_stack: Vec::new(),
            suspended_scene_request: None,
            current_scene_no: None,
            current_scene_name: None,
            current_line_no: -1,
            unknown_opcodes: BTreeMap::new(),
            unknown_forms: BTreeMap::new(),
            unhandled_form_chains: std::collections::HashSet::new(),

            steps: 0,
            halted: false,
            delayed_ret_form: None,
            script_input_synced_this_frame: false,
            yield_safe_after_step: false,
            user_cmd_names,
            call_cmd_names: Arc::default(),
            scene_pck_cache: None,
            scene_stream_cache: BTreeMap::new(),
        }
    }

    pub fn with_config(cfg: VmConfig, stream: SceneStream<'a>, ctx: CommandContext) -> Self {
        let user_cmd_names = stream.scn_cmd_name_map.clone();
        let base_call = CallFrame {
            return_pc: 0,
            return_scene_no: None,
            return_scene_name: None,
            return_line_no: -1,
            ret_form: cfg.fm_void,
            return_override: None,
            excall_proc: false,
            frame_action_proc: false,
            arg_cnt: 0,
            delayed_ret_form: None,
            user_props: Vec::new(),
            int_args: Self::blank_call_int_args_for(&ctx),
            str_args: Self::blank_call_str_args_for(&ctx),
        };
        Self {
            cfg,
            stream,
            ctx,
            int_stack: Vec::new(),
            str_stack: Vec::new(),
            element_points: Vec::new(),
            call_stack: vec![base_call],
            gosub_return_stack: Vec::new(),
            user_props: BTreeMap::new(),
            scene_user_props: BTreeMap::new(),
            scene_stack: Vec::new(),
            suspended_scene_request: None,
            current_scene_no: None,
            current_scene_name: None,
            current_line_no: -1,
            unknown_opcodes: BTreeMap::new(),
            unknown_forms: BTreeMap::new(),
            unhandled_form_chains: std::collections::HashSet::new(),

            steps: 0,
            halted: false,
            delayed_ret_form: None,
            script_input_synced_this_frame: false,
            yield_safe_after_step: false,
            user_cmd_names,
            call_cmd_names: Arc::default(),
            scene_pck_cache: None,
            scene_stream_cache: BTreeMap::new(),
        }
    }

    pub fn is_blocked(&mut self) -> bool {
        self.ctx.wait_poll()
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }

    pub fn proc_generation(&self) -> u64 {
        self.ctx.proc_generation()
    }

    pub fn last_proc_kind(&self) -> runtime::ProcKind {
        self.ctx.last_proc_kind()
    }

    pub fn current_scene_name(&self) -> Option<&str> {
        self.current_scene_name.as_deref()
    }

    pub fn current_line_no(&self) -> i32 {
        self.current_line_no
    }

    pub fn current_scene_no(&self) -> Option<usize> {
        self.current_scene_no
    }

    pub fn take_runtime_load_completed(&mut self) -> bool {
        self.ctx.take_runtime_load_completed()
    }

    fn configured_scene(&self, key: &str) -> Option<(String, i32)> {
        let entry = self.ctx.tables.gameexe.as_ref()?.get_entry(key)?;
        let scene = entry.item_unquoted(0)?.trim();
        let label = entry.item_unquoted(1).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        (!scene.is_empty()).then(|| (scene.to_string(), label))
    }

    fn call_frame_hook_scene(&mut self, key: &'static str, scene: &str, label: i32) -> Result<()> {
        self.farcall_scene_name_ex(scene, label, self.cfg.fm_void, false, &[])?;
        self.scene_stack
            .last_mut()
            .expect("new farcall")
            .frame_hook_proc = true;
        self.halted = false;
        self.suspended_scene_request = Some(key);
        Ok(())
    }

    pub fn take_suspended_scene_request(&mut self) -> Option<&'static str> {
        self.suspended_scene_request.take()
    }

    pub fn call_load_after_scene(&mut self) -> Result<bool> {
        let Some((scene, label)) = self.configured_scene("LOAD_AFTER_CALL") else {
            return Ok(false);
        };
        self.call_frame_hook_scene("LOAD_AFTER_CALL", &scene, label)?;
        Ok(true)
    }

    pub fn call_selection_start_scene(&mut self) -> Result<bool> {
        if !self.ctx.take_pending_selection_start_call() {
            return Ok(false);
        }
        let choice = &self.ctx.globals.selbtn;
        let scene = choice.sel_start_call_scn.clone();
        let label = choice.sel_start_call_z_no as i32;
        self.call_frame_hook_scene("SEL_START_CALL", &scene, label)?;
        Ok(true)
    }

    pub fn call_syscom_configured_scene(&mut self, key: &str) -> Result<bool> {
        // Match the original C++ Gp_ini fields: SAVE_SCENE, LOAD_SCENE and
        // CONFIG_SCENE store both scene name and z label number.  GameexeConfig
        // get_unquoted() returns only the first item, so using it here loses the
        // z value and incorrectly calls sys10_sc00,0.  Rewrite's Gameexe has:
        //   #SAVE_SCENE   = "sys10_sc00",02
        //   #LOAD_SCENE   = "sys10_sc00",03
        //   #CONFIG_SCENE = "sys10_sc00",04
        // The original calls tnm_scene_proc_farcall(name, z, FM_VOID, true, false).
        let Some((scene_name, z_no)) = self.configured_scene(key) else {
            return Ok(false);
        };
        if crate::perf_flags::is_set("SG_PROC_FLOW_TRACE") {
            eprintln!(
                "[SG_PROC_FLOW] syscom_config_scene key={} target={} z={} before_scene={:?} line={} scene_stack={} call_depth={}",
                key,
                scene_name,
                z_no,
                self.current_scene_name.as_deref(),
                self.current_line_no,
                self.scene_stack.len(),
                self.call_stack.len()
            );
        }
        self.farcall_scene_name_ex(&scene_name, z_no, self.cfg.fm_void, true, &[])?;
        if crate::perf_flags::is_set("SG_PROC_FLOW_TRACE") {
            eprintln!(
                "[SG_PROC_FLOW] syscom_config_scene entered key={} now_scene={:?} line={} scene_stack={} call_depth={}",
                key,
                self.current_scene_name.as_deref(),
                self.current_line_no,
                self.scene_stack.len(),
                self.call_stack.len()
            );
        }
        Ok(true)
    }

    fn vm_trace_matches(&self) -> bool {
        // This guard runs for every stack operation, including while tracing
        // is off. The flag already has process-lifetime semantics; avoid a
        // string-key dispatch through the full flag table on this hot path.
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| crate::perf_flags::is_set("SIGLUS_TRACE_VM")) {
            return false;
        }
        if let Some(filter) = crate::perf_flags::value("SIGLUS_TRACE_VM_SCENE") {
            if !filter.is_empty() && self.current_scene_name.as_deref() != Some(filter) {
                return false;
            }
        }
        if let Some(range) = crate::perf_flags::value("SIGLUS_TRACE_VM_PC") {
            if let Some((start, end)) = range.split_once("..") {
                let parse = |s: &str| {
                    usize::from_str_radix(s.trim_start_matches("0x"), 16)
                        .or_else(|_| s.parse::<usize>())
                };
                if let (Ok(start), Ok(end)) = (parse(start), parse(end)) {
                    let pc = self.stream.get_prg_cntr();
                    if pc < start || pc > end {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn vm_trace_stack_summary(&self) -> String {
        let mut out = String::new();
        let int_tail_start = self.int_stack.len().saturating_sub(8);
        let int_tail = &self.int_stack[int_tail_start..];
        let _ = write!(
            &mut out,
            "call_depth={} int_len={} str_len={} elm_points={:?} int_tail={:?}",
            self.call_stack.len(),
            self.int_stack.len(),
            self.str_stack.len(),
            self.element_points,
            int_tail
        );
        if let Some(last) = self.str_stack.last() {
            let preview = if last.chars().count() > 48 {
                let mut tmp = last.chars().take(48).collect::<String>();
                tmp.push('…');
                tmp
            } else {
                last.clone()
            };
            let _ = write!(&mut out, " str_top={:?}", preview);
        }
        out
    }

    fn vm_trace(&self, pc: Option<usize>, msg: impl std::fmt::Display) {
        if !self.vm_trace_matches() {
            return;
        }
        let scene = self.current_scene_name.as_deref().unwrap_or("<none>");
        let scene_no = self
            .current_scene_no
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        let pc_text = pc
            .map(|v| format!("0x{v:x}"))
            .unwrap_or_else(|| "-".to_string());
        eprintln!(
            "[SG_VM_TRACE] scene={} scene_no={} line={} pc={} {} | {}",
            scene,
            scene_no,
            self.current_line_no,
            pc_text,
            msg,
            self.vm_trace_stack_summary()
        );
    }

    fn vm_opcode_name(opcode: u8) -> &'static str {
        match opcode {
            CD_NONE => "NONE",
            CD_NL => "NL",
            CD_PUSH => "PUSH",
            CD_POP => "POP",
            CD_COPY => "COPY",
            CD_PROPERTY => "PROPERTY",
            CD_COPY_ELM => "COPY_ELM",
            CD_DEC_PROP => "DEC_PROP",
            CD_ELM_POINT => "ELM_POINT",
            CD_ARG => "ARG",
            CD_GOTO => "GOTO",
            CD_GOTO_TRUE => "GOTO_TRUE",
            CD_GOTO_FALSE => "GOTO_FALSE",
            CD_GOSUB => "GOSUB",
            CD_GOSUBSTR => "GOSUBSTR",
            CD_RETURN => "RETURN",
            CD_EOF => "EOF",
            CD_ASSIGN => "ASSIGN",
            CD_OPERATE_1 => "OPERATE_1",
            CD_OPERATE_2 => "OPERATE_2",
            CD_COMMAND => "COMMAND",
            CD_TEXT => "TEXT",
            CD_NAME => "NAME",
            CD_SEL_BLOCK_START => "SEL_BLOCK_START",
            CD_SEL_BLOCK_END => "SEL_BLOCK_END",
            _ => "UNKNOWN",
        }
    }

    fn vm_trace_opcode(&self, pc: usize, opcode: u8, phase: &str) {
        if !self.vm_trace_matches() {
            return;
        }
        self.vm_trace(
            Some(pc),
            format_args!(
                "{} opcode={}({:#04x})",
                phase,
                Self::vm_opcode_name(opcode),
                opcode
            ),
        );
    }
    fn sg_debug_enabled() -> bool {
        crate::perf_flags::is_set("SG_DEBUG")
    }

    fn sg_cgm_coord_trace(&self, msg: impl AsRef<str>) {
        if !Self::sg_debug_enabled() {
            return;
        }
        let scene = self.current_scene_name.as_deref().unwrap_or("<none>");
        let scene_no = self
            .current_scene_no
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        eprintln!(
            "[SG_DEBUG][CGM_COORD_TRACE][VM] scene={} scene_no={} line={} pc=0x{:x} {}",
            scene,
            scene_no,
            self.current_line_no,
            self.stream.get_prg_cntr(),
            msg.as_ref()
        );
    }

    fn trace_cgm_coord_assign(&self, elm: &[i32], rhs: &Value) {
        if !Self::sg_debug_enabled() || elm.len() < 3 {
            return;
        }
        let array_op = if self.ctx.ids.elm_array != 0 {
            self.ctx.ids.elm_array
        } else {
            crate::runtime::forms::codes::ELM_ARRAY
        };
        if elm[1] != array_op {
            return;
        }
        let head = elm[0] as u32;
        let idx = elm[2];
        if head == crate::runtime::forms::codes::elm_value::GLOBAL_B as u32 {
            let interesting = (100..=129).contains(&idx)
                || (140..=169).contains(&idx)
                || (180..=209).contains(&idx);
            if interesting {
                self.sg_cgm_coord_trace(format!("global B[{}] <- {:?}", idx, rhs));
            }
        } else if head == crate::runtime::forms::codes::elm_value::GLOBAL_S as u32
            && (1120..=1139).contains(&idx)
        {
            self.sg_cgm_coord_trace(format!("global S[{}] <- {:?}", idx, rhs));
        }
    }

    fn cf_branch_trace_interesting_line(&self) -> bool {
        if self.current_scene_name.as_deref() != Some("sys10_cf01") {
            return false;
        }
        matches!(self.current_line_no, 700..=730 | 870..=895)
    }

    fn cf_condition_trace_interesting_line(&self) -> bool {
        if !Self::sg_debug_enabled() {
            return false;
        }
        matches!(self.current_scene_name.as_deref(), Some("sys10_cf01"))
            && matches!(self.current_line_no, 700..=730 | 870..=895)
    }

    fn cf_condition_trace_prop_name(prop_id: u16) -> Option<&'static str> {
        match prop_id {
            14 => Some("ip_mx"),
            15 => Some("ip_my"),
            16 => Some("ip_wheel"),
            18 => Some("ip_bl_is"),
            19 => Some("ip_br_is"),
            20 => Some("ip_bl_on"),
            21 => Some("ip_br_on"),
            22 => Some("ip_key_enable_enter"),
            23 => Some("ip_key_enable_esc"),
            24 => Some("ip_key_is_enter"),
            25 => Some("ip_key_is_esc"),
            26 => Some("ip_key_on_enter"),
            27 => Some("ip_key_on_esc"),
            39 => Some("cntr_now"),
            40 => Some("cntr_exit"),
            41 => Some("skip_flag"),
            _ => None,
        }
    }

    fn cf_condition_trace_value_summary(
        &self,
        cell: &UserPropCell,
        array_idx: Option<usize>,
    ) -> String {
        if let Some(idx) = array_idx {
            if cell.form == self.cfg.fm_intlist {
                return format!(
                    "intlist[{}]={}",
                    idx,
                    cell.int_list.get(idx).copied().unwrap_or(0)
                );
            }
            if cell.form == self.cfg.fm_strlist {
                return format!(
                    "strlist[{}]={:?}",
                    idx,
                    cell.str_list.get(idx).cloned().unwrap_or_default()
                );
            }
            if let Some(slot) = cell.list_items.get(idx) {
                return format!(
                    "list[{}] form={} int={} str={:?} int_list_len={} str_list_len={} items={}",
                    idx,
                    slot.form,
                    slot.int_value,
                    slot.str_value,
                    slot.int_list.len(),
                    slot.str_list.len(),
                    slot.list_items.len()
                );
            }
            return format!(
                "array[{}] <missing> form={} int_list_len={} str_list_len={} items={}",
                idx,
                cell.form,
                cell.int_list.len(),
                cell.str_list.len(),
                cell.list_items.len()
            );
        }
        if cell.form == self.cfg.fm_int {
            return format!("int={}", cell.int_value);
        }
        if cell.form == self.cfg.fm_str {
            return format!("str={:?}", cell.str_value);
        }
        if cell.form == self.cfg.fm_intlist {
            let preview = cell.int_list.iter().take(20).copied().collect::<Vec<_>>();
            return format!("intlist len={} head={:?}", cell.int_list.len(), preview);
        }
        if cell.form == self.cfg.fm_strlist {
            let preview = cell.str_list.iter().take(6).cloned().collect::<Vec<_>>();
            return format!("strlist len={} head={:?}", cell.str_list.len(), preview);
        }
        format!(
            "form={} int={} str={:?} int_list_len={} str_list_len={} items={}",
            cell.form,
            cell.int_value,
            cell.str_value,
            cell.int_list.len(),
            cell.str_list.len(),
            cell.list_items.len()
        )
    }

    fn sg_cf_condition_trace(&self, pc: usize, msg: impl AsRef<str>) {
        if !Self::sg_debug_enabled() {
            return;
        }
        let scene = self.current_scene_name.as_deref().unwrap_or("<none>");
        let scene_no = self
            .current_scene_no
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        let int_tail_start = self.int_stack.len().saturating_sub(12);
        let int_tail = &self.int_stack[int_tail_start..];
        eprintln!(
            "[SG_DEBUG][CF_CONDITION_TRACE] scene={} scene_no={} line={} pc=0x{:x} {} | int_tail={:?}",
            scene,
            scene_no,
            self.current_line_no,
            pc,
            msg.as_ref(),
            int_tail
        );
    }

    fn trace_cf_condition_user_prop_read(
        &self,
        pc: usize,
        prop_id: u16,
        array_idx: Option<usize>,
        cell: &UserPropCell,
        elm: &[i32],
    ) {
        if !self.cf_condition_trace_interesting_line() {
            return;
        }
        let Some(name) = Self::cf_condition_trace_prop_name(prop_id) else {
            return;
        };
        self.sg_cf_condition_trace(
            pc,
            format!(
                "kind=USER_PROP_READ prop={}({}) array={:?} value={} elm={:?}",
                prop_id,
                name,
                array_idx,
                self.cf_condition_trace_value_summary(cell, array_idx),
                elm
            ),
        );
    }

    fn trace_cf_condition_user_prop_assign(
        &self,
        pc: usize,
        prop_id: u16,
        array_idx: Option<usize>,
        old: Option<&UserPropCell>,
        new: Option<&UserPropCell>,
        rhs: &Value,
        elm: &[i32],
    ) {
        if !self.cf_condition_trace_interesting_line() {
            return;
        }
        let Some(name) = Self::cf_condition_trace_prop_name(prop_id) else {
            return;
        };
        let old_summary = old
            .map(|cell| self.cf_condition_trace_value_summary(cell, array_idx))
            .unwrap_or_else(|| "<default/missing>".to_string());
        let new_summary = new
            .map(|cell| self.cf_condition_trace_value_summary(cell, array_idx))
            .unwrap_or_else(|| "<missing>".to_string());
        self.sg_cf_condition_trace(
            pc,
            format!(
                "kind=USER_PROP_ASSIGN prop={}({}) array={:?} old={} new={} rhs={:?} elm={:?}",
                prop_id, name, array_idx, old_summary, new_summary, rhs, elm
            ),
        );
    }

    fn cf_condition_op_name(opr: u8) -> &'static str {
        match opr {
            OP_PLUS => "+",
            OP_MINUS => "-",
            OP_MULTIPLE => "*",
            OP_DIVIDE => "/",
            OP_AMARI => "%",
            OP_EQUAL => "==",
            OP_NOT_EQUAL => "!=",
            OP_GREATER => ">",
            OP_GREATER_EQUAL => ">=",
            OP_LESS => "<",
            OP_LESS_EQUAL => "<=",
            OP_LOGICAL_AND => "&&",
            OP_LOGICAL_OR => "||",
            OP_TILDE => "~",
            OP_AND => "&",
            OP_OR => "|",
            OP_HAT => "^",
            OP_SL => "<<",
            OP_SR => ">>",
            OP_SR3 => ">>>",
            _ => "?",
        }
    }

    fn cf_branch_trace_stack_snapshot(&self) -> String {
        let int_tail_start = self.int_stack.len().saturating_sub(16);
        let int_tail = &self.int_stack[int_tail_start..];
        let str_tail_start = self.str_stack.len().saturating_sub(4);
        let str_tail = &self.str_stack[str_tail_start..];
        let (cur_l, cur_s, arg_cnt) = if let Some(frame) = self.call_stack.last() {
            let l_take = frame.int_args.len().min(16);
            let s_take = frame.str_args.len().min(6);
            (
                format!("{:?}", &frame.int_args[..l_take]),
                format!("{:?}", &frame.str_args[..s_take]),
                frame.arg_cnt,
            )
        } else {
            ("[]".to_string(), "[]".to_string(), 0)
        };
        format!(
            "int_len={} int_tail={:?} str_len={} str_tail={:?} elm_points={:?} call_depth={} arg_cnt={} cur_call_l0_15={} cur_call_s0_5={}",
            self.int_stack.len(),
            int_tail,
            self.str_stack.len(),
            str_tail,
            self.element_points,
            self.call_stack.len(),
            arg_cnt,
            cur_l,
            cur_s,
        )
    }

    fn sg_cf_branch_trace(&self, pc: usize, msg: impl AsRef<str>) {
        if !Self::sg_debug_enabled() {
            return;
        }
        let scene = self.current_scene_name.as_deref().unwrap_or("<none>");
        let scene_no = self
            .current_scene_no
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        eprintln!(
            "[SG_DEBUG][CF_BRANCH_TRACE] scene={} scene_no={} line={} pc=0x{:x} {} | {}",
            scene,
            scene_no,
            self.current_line_no,
            pc,
            msg.as_ref(),
            self.cf_branch_trace_stack_snapshot(),
        );
    }

    fn trace_cf_branch_goto(
        &self,
        pc: usize,
        opcode_name: &str,
        label_no: i32,
        cond: i32,
        taken: bool,
        before_tail: &[i32],
    ) {
        if self.cf_branch_trace_interesting_line() {
            self.sg_cf_branch_trace(
                pc,
                format!(
                    "kind=GOTO opcode={} label={} cond={} taken={} before_int_tail={:?}",
                    opcode_name, label_no, cond, taken, before_tail
                ),
            );
        }
    }

    fn trace_cf_branch_farcall(
        &self,
        pc: usize,
        scene_name: &str,
        z_no: i32,
        ret_form: i32,
        ex_call_proc: bool,
        scratch_source_args: &[Value],
    ) {
        if !(self.current_scene_name.as_deref() == Some("sys10_cf01")
            && matches!(self.current_line_no, 700..=730 | 870..=895)
            && matches!(scene_name, "sys10_sm00" | "sys10_cf00")
            && matches!(z_no, 14 | 15))
        {
            return;
        }
        let args_dbg = scratch_source_args
            .iter()
            .map(|v| format!("{v:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        self.sg_cf_branch_trace(
            pc,
            format!(
                "kind=FARCALL target={} z={} ret_form={} ex_call_proc={} argc={} args=[{}]",
                scene_name,
                z_no,
                ret_form,
                ex_call_proc,
                scratch_source_args.len(),
                args_dbg
            ),
        );
    }

    fn sg_omv_trace(&self, msg: impl AsRef<str>) {
        if !Self::sg_debug_enabled() {
            return;
        }
        let scene = self.current_scene_name.as_deref().unwrap_or("<none>");
        let scene_no = self
            .current_scene_no
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        eprintln!(
            "[SG_DEBUG][OMV_TRACE] scene={} scene_no={} line={} pc=0x{:x} {}",
            scene,
            scene_no,
            self.current_line_no,
            self.stream.get_prg_cntr(),
            msg.as_ref()
        );
    }

    fn sg_omv_trace_command(
        &self,
        phase: &str,
        elm: &[i32],
        form_id: i32,
        op_id: i32,
        al_id: i32,
        ret_form: i32,
        args: &[Value],
    ) {
        if !Self::sg_debug_enabled() {
            return;
        }

        let label = if form_id == crate::runtime::forms::codes::elm_value::GLOBAL_JUMP
            || (form_id == crate::runtime::forms::codes::FM_GLOBAL
                && op_id == crate::runtime::forms::codes::elm_value::GLOBAL_JUMP)
        {
            Some("GLOBAL.JUMP")
        } else if form_id == crate::runtime::forms::codes::elm_value::GLOBAL_FARCALL
            || (form_id == crate::runtime::forms::codes::FM_GLOBAL
                && op_id == crate::runtime::forms::codes::elm_value::GLOBAL_FARCALL)
        {
            Some("GLOBAL.FARCALL")
        } else if (form_id as u32 == constants::global_form::SYSCOM
            || form_id == constants::fm::SYSCOM)
            && op_id == crate::runtime::forms::codes::elm_value::SYSCOM_CALL_EX
        {
            Some("SYSCOM.CALL_EX")
        } else if form_id as u32 == constants::global_form::MOV || form_id == constants::fm::MOV {
            Some("MOV")
        } else if form_id == constants::fm::OBJECT
            && matches!(
                op_id,
                crate::runtime::forms::codes::object_op::CREATE_MOVIE
                    | crate::runtime::forms::codes::object_op::CREATE_MOVIE_LOOP
                    | crate::runtime::forms::codes::object_op::CREATE_MOVIE_WAIT
                    | crate::runtime::forms::codes::object_op::CREATE_MOVIE_WAIT_KEY
            )
        {
            Some("OBJECT.CREATE_MOVIE")
        } else {
            None
        };
        let Some(label) = label else {
            return;
        };

        let args_dbg = args
            .iter()
            .take(8)
            .map(|v| format!("{v:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        self.sg_omv_trace(format!(
            "{} {} form={} op={} al_id={} ret_form={} elm={:?} argc={} args=[{}]",
            phase,
            label,
            form_id,
            op_id,
            al_id,
            ret_form,
            elm,
            args.len(),
            args_dbg
        ));
    }

    fn vm_scn_cmd_context(&self, pc: usize) -> String {
        let cnt = self.stream.header.scn_cmd_cnt.max(0) as usize;
        let mut prev: Option<(usize, usize)> = None;
        let mut next: Option<(usize, usize)> = None;
        for cmd_no in 0..cnt {
            let Ok(off) = self.stream.scn_cmd_offset(cmd_no) else {
                continue;
            };
            if off <= pc {
                prev = Some(match prev {
                    Some(cur) if cur.1 > off => cur,
                    _ => (cmd_no, off),
                });
            }
            if off > pc {
                next = Some(match next {
                    Some(cur) if cur.1 < off => cur,
                    _ => (cmd_no, off),
                });
            }
        }

        let mut out = String::new();
        if let Some((cmd_no, off)) = prev {
            let name = self
                .stream
                .scn_cmd_name_map
                .get(&(cmd_no as u32))
                .map(String::as_str)
                .unwrap_or("<unnamed>");
            let _ = write!(
                &mut out,
                "prev_scn_cmd=#{}:{}@0x{:x} delta={} ",
                cmd_no,
                name,
                off,
                pc.saturating_sub(off)
            );
        } else {
            let _ = write!(&mut out, "prev_scn_cmd=<none> ");
        }
        if let Some((cmd_no, off)) = next {
            let name = self
                .stream
                .scn_cmd_name_map
                .get(&(cmd_no as u32))
                .map(String::as_str)
                .unwrap_or("<unnamed>");
            let _ = write!(
                &mut out,
                "next_scn_cmd=#{}:{}@0x{:x} distance={}",
                cmd_no,
                name,
                off,
                off.saturating_sub(pc)
            );
        } else {
            let _ = write!(&mut out, "next_scn_cmd=<none>");
        }
        out
    }

    pub fn take_script_proc_request(&mut self) -> bool {
        let requested = self.ctx.excall_state.script_proc_requested;
        self.ctx.excall_state.script_proc_requested = false;
        requested
    }

    pub fn take_script_proc_pop_request(&mut self) -> bool {
        let requested = self.ctx.excall_state.script_proc_pop_requested;
        self.ctx.excall_state.script_proc_pop_requested = false;
        requested
    }

    fn mark_excall_script_proc_requested(&mut self) {
        self.halted = false;
        self.ctx.excall_state.ex_call_flag = true;
        self.ctx.excall_state.script_proc_requested = true;
    }

    fn mark_excall_script_proc_pop_requested(&mut self) {
        self.ctx.excall_state.ex_call_flag = false;
        self.ctx.excall_state.script_proc_pop_requested = true;
        self.ctx.input.clear_all();
        // The host restores the caller's suspended wait when it pops EXCALL.
        self.ctx.request_proc_boundary(runtime::ProcKind::Script);
    }

    fn push_call_arg_value(&mut self, arg: &Value) {
        match arg {
            Value::NamedArg { value, .. } => self.push_call_arg_value(value),
            Value::Int(n) => self.push_int(*n as i32),
            Value::Str(s) => self.push_str(s.clone()),
            Value::Element(elm) => self.push_element(elm.clone()),
            Value::List(items) => {
                for item in items {
                    self.push_call_arg_value(item);
                }
            }
        }
    }

    fn run_user_cmd_inline_at_offset(
        &mut self,
        cmd_name: &str,
        offset: usize,
        return_pc: usize,
        end_offset: Option<usize>,
        _expected_return_pc: Option<usize>,
        ret_form: i32,
        call_args: &[Value],
        frame_action_proc: bool,
    ) -> Result<bool> {
        let base_depth = self.call_stack.len();
        let saved_halted = self.halted;
        let saved_scene_no = self.current_scene_no;
        let saved_pc = self.stream.get_prg_cntr();
        let saved_call_stack = self.call_stack.clone();
        let saved_caller_return = self
            .call_stack
            .last()
            .map(|caller| (caller.return_pc, caller.ret_form));
        let saved_int_stack = self.int_stack.clone();
        let saved_str_stack = self.str_stack.clone();
        let saved_element_points = self.element_points.clone();
        let saved_gosub_return_stack = self.gosub_return_stack.clone();

        if let Some(caller) = self.call_stack.last_mut() {
            if crate::perf_flags::is_set("SIGLUS_TRACE_CALL_RETURN_PC") {
                eprintln!(
                    "[SG_CALL_PC] inline set cmd={} depth={} saved_pc=0x{:x} return_pc=0x{:x} old=0x{:x}",
                    cmd_name, base_depth, saved_pc, return_pc, caller.return_pc
                );
            }
            caller.return_pc = return_pc;
            caller.ret_form = ret_form;
        }
        for arg in call_args {
            self.push_call_arg_value(arg);
        }
        self.call_stack.push(self.make_call_frame(
            self.cfg.fm_void,
            false,
            frame_action_proc,
            call_args.len(),
            None,
        ));
        self.stream.set_prg_cntr(offset)?;

        if crate::perf_flags::is_set("SIGLUS_TRACE_FRAME_ACTION_CALL") {
            eprintln!(
                "[SG_FRAME_ACTION_CALL] run cmd={} scene={:?} offset=0x{:x} return_pc=0x{:x} args={:?}",
                cmd_name, self.current_scene_no, offset, return_pc, call_args
            );
        }

        let max_steps = crate::perf_flags::value("SIGLUS_INLINE_USER_CMD_MAX_STEPS")
            .map(|s| s.to_string())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let mut steps: u64 = 0;
        let mut run_error = None;
        loop {
            if let Some(end) = end_offset {
                if self.stream.get_prg_cntr() >= end {
                    break;
                }
            }
            let wait_generation_before_step = self.ctx.wait.block_generation();
            let proc_generation_before_step = self.ctx.proc_generation();
            let running = match self.step_inner(false) {
                Ok(v) => v,
                Err(e) => {
                    run_error = Some(e);
                    break;
                }
            };
            if self.halted || !running {
                break;
            }
            if self.ctx.proc_generation() != proc_generation_before_step {
                break;
            }
            if self.ctx.wait.block_generation() != wait_generation_before_step
                && self.ctx.wait_poll()
            {
                break;
            }
            if self.call_stack.len() == base_depth {
                // Inline user commands are isolated script-proc calls.  Once
                // their temporary call frame has returned, control belongs
                // back to the outer VM even if the inner script's restored PC
                // is not the synthetic continuation we installed.  Continuing
                // here can execute data bytes after a nested gosub return.
                break;
            }
            steps = steps.saturating_add(1);
            if max_steps > 0 && steps >= max_steps {
                run_error = Some(anyhow!(
                    "inline user command exceeded SIGLUS_INLINE_USER_CMD_MAX_STEPS: cmd={}",
                    cmd_name
                ));
                break;
            }
        }

        let captured_inline_return = if ret_form == self.cfg.fm_int || ret_form == self.cfg.fm_label
        {
            if self.int_stack.len() > saved_int_stack.len() {
                self.int_stack.last().copied().map(|v| Value::Int(v as i64))
            } else {
                None
            }
        } else if ret_form == self.cfg.fm_str {
            if self.str_stack.len() > saved_str_stack.len() {
                self.str_stack.last().cloned().map(Value::Str)
            } else {
                None
            }
        } else {
            None
        };

        if self.current_scene_no == saved_scene_no {
            self.int_stack = saved_int_stack;
            self.str_stack = saved_str_stack;
            self.element_points = saved_element_points;
            self.gosub_return_stack = saved_gosub_return_stack;
            self.call_stack = saved_call_stack;
            self.halted = saved_halted;
            self.stream.set_prg_cntr(saved_pc)?;
        }
        if let (Some((return_pc, ret_form)), Some(caller)) = (
            saved_caller_return,
            self.call_stack.get_mut(base_depth.saturating_sub(1)),
        ) {
            if crate::perf_flags::is_set("SIGLUS_TRACE_CALL_RETURN_PC") {
                eprintln!(
                    "[SG_CALL_PC] inline restore cmd={} depth={} return_pc=0x{:x} old=0x{:x}",
                    cmd_name, base_depth, return_pc, caller.return_pc
                );
            }
            caller.return_pc = return_pc;
            caller.ret_form = ret_form;
        }
        if let Some(v) = captured_inline_return {
            self.ctx.stack.push(v);
        }

        if let Some(e) = run_error {
            return Err(e);
        }

        Ok(true)
    }

    /// Reuse the pack already decoded by the host when selecting the boot
    /// scene. Otherwise the first restart decrypts and detects its codec again.
    pub(crate) fn with_scene_pack(mut self, pack: ScenePck) -> Self {
        self.scene_pck_cache = Some(pack);
        self
    }

    fn ensure_scene_pck_cache(&mut self) -> Result<()> {
        if self.scene_pck_cache.is_none() {
            #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
            {
                let scene_pck_path = self.ctx.project_dir.join("Scene.pck");
                let bytes = crate::resource::read_file_bytes(&scene_pck_path)?;
                let key_cfg = ["key.toml", "Key.toml"].iter().find_map(|name| {
                    let p = self.ctx.project_dir.join(name);
                    if !crate::resource::wasm_path_is_file(&p) {
                        return None;
                    }
                    let text = crate::resource::read_file_to_string(&p).ok()?;
                    siglus_assets::key_toml::parse_key_toml(&text).ok()
                });
                let exe = key_cfg
                    .as_ref()
                    .and_then(|cfg| cfg.exe_key16)
                    .map(|v| v.to_vec());
                let string_encryption_override = key_cfg
                    .map(|cfg| cfg.override_string_encryption)
                    .unwrap_or_default();
                let opt = ScenePckDecodeOptions {
                    exe_angou_element: exe,
                    easy_angou_code: Some(siglus_assets::keys::SCENE_KEY.to_vec()),
                    string_encryption_override,
                };
                self.scene_pck_cache = Some(ScenePck::load_and_rebuild_from_bytes(bytes, &opt)?);
            }

            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            {
                let scene_pck_path = crate::resource::find_scene_pck_path(&self.ctx.project_dir)?;
                let opt = crate::resource::load_scene_pck_decode_options(&self.ctx.project_dir)?;
                self.scene_pck_cache = Some(ScenePck::load_and_rebuild(&scene_pck_path, &opt)?);
            }
            let active_append = self.ctx.globals.append_dir.clone();
            self.ctx.install_scene_metadata(
                &active_append,
                self.scene_pck_cache
                    .as_ref()
                    .expect("scene pck cache initialized"),
            )?;
        }
        Ok(())
    }

    fn cached_scene_stream(&mut self, scene_no: usize) -> Result<SceneStream<'a>> {
        self.ensure_scene_pck_cache()?;
        if !self.scene_stream_cache.contains_key(&scene_no) {
            let (chunk, string_codec) = {
                let pck = self
                    .scene_pck_cache
                    .as_ref()
                    .expect("scene pck cache initialized");
                (pck.scn_data_slice(scene_no)?.to_vec(), pck.string_codec)
            };
            let chunk_leaked: &'static [u8] = Box::leak(chunk.into_boxed_slice());
            let stream = SceneStream::new_with_string_codec(chunk_leaked, string_codec)?;
            self.scene_stream_cache.insert(scene_no, stream);
        }
        Ok(self
            .scene_stream_cache
            .get(&scene_no)
            .expect("scene stream cached")
            .clone())
    }

    fn find_scene_no_by_name(pck: &ScenePck, name: &str) -> Option<usize> {
        pck.scn_name_map.iter().find_map(|(scene_name, scene_no)| {
            if siglus_name_eq(scene_name, name) {
                Some(*scene_no)
            } else {
                None
            }
        })
    }

    fn requested_user_command_scene_no(&mut self, scn_name: Option<&str>) -> Result<Option<usize>> {
        let Some(name) = scn_name.filter(|name| !name.is_empty()) else {
            return Ok(self.current_scene_no);
        };
        self.ensure_scene_pck_cache()?;
        let pck = self
            .scene_pck_cache
            .as_ref()
            .ok_or_else(|| anyhow!("scene pck cache is not initialized"))?;
        Ok(Self::find_scene_no_by_name(pck, name))
    }

    fn resolve_user_command_by_name(
        &mut self,
        requested_scene_no: usize,
        cmd_name: &str,
    ) -> Result<Option<ResolvedUserCommand>> {
        let local_names = if self.current_scene_no == Some(requested_scene_no) {
            self.user_cmd_names.clone()
        } else {
            self.cached_scene_stream(requested_scene_no)?
                .scn_cmd_name_map
                .clone()
        };

        self.ensure_scene_pck_cache()?;
        let (inc_cmd_cnt, encoded_no, include_command, inc_target, canonical_name) = {
            let pck = self
                .scene_pck_cache
                .as_ref()
                .ok_or_else(|| anyhow!("scene pck cache is not initialized"))?;
            let inc_cmd_cnt = pck.inc_cmds.len();
            let Some((encoded_no, include_command)) = resolve_named_user_command_number(
                &pck.inc_cmd_name_map,
                &local_names,
                inc_cmd_cnt,
                cmd_name,
            ) else {
                return Ok(None);
            };
            let inc_target = if include_command {
                pck.inc_cmds.get(encoded_no).copied()
            } else {
                None
            };
            let canonical_name = if include_command {
                pck.inc_cmd_name_map.get(&(encoded_no as u32)).cloned()
            } else {
                local_names
                    .get(&((encoded_no - inc_cmd_cnt) as u32))
                    .cloned()
            };
            (
                inc_cmd_cnt,
                encoded_no,
                include_command,
                inc_target,
                canonical_name,
            )
        };

        // C_tnm_scene_lexer::get_user_cmd_no() searches pack-level include
        // commands before scene-local commands. A scene-local command with the
        // same name is therefore shadowed by the include command.
        if include_command {
            let target = inc_target.ok_or_else(|| {
                anyhow!(
                    "include user command {} is missing from Scene.pck inc_cmds",
                    encoded_no
                )
            })?;
            if target.scn_no < 0 || target.offset < 0 {
                bail!(
                    "invalid include user command target: cmd_no={} name={} scn_no={} offset={}",
                    encoded_no,
                    canonical_name.as_deref().unwrap_or(cmd_name),
                    target.scn_no,
                    target.offset
                );
            }
            return Ok(Some(ResolvedUserCommand {
                encoded_no,
                name: canonical_name.unwrap_or_else(|| cmd_name.to_string()),
                target_scene_no: target.scn_no as usize,
                target_offset: target.offset as usize,
                include_command: true,
            }));
        }

        let local_cmd_no = encoded_no - inc_cmd_cnt;
        let target_offset = if self.current_scene_no == Some(requested_scene_no) {
            self.stream.scn_cmd_offset(local_cmd_no)?
        } else {
            self.cached_scene_stream(requested_scene_no)?
                .scn_cmd_offset(local_cmd_no)?
        };

        Ok(Some(ResolvedUserCommand {
            encoded_no,
            name: canonical_name.unwrap_or_else(|| cmd_name.to_string()),
            target_scene_no: requested_scene_no,
            target_offset,
            include_command: false,
        }))
    }

    fn resolve_user_command_by_id(
        &mut self,
        requested_scene_no: usize,
        cmd_no: usize,
    ) -> Result<ResolvedUserCommand> {
        self.ensure_scene_pck_cache()?;
        let (inc_cmd_cnt, inc_target, inc_name) = {
            let pck = self
                .scene_pck_cache
                .as_ref()
                .ok_or_else(|| anyhow!("scene pck cache is not initialized"))?;
            let inc_target = pck.inc_cmds.get(cmd_no).copied();
            let inc_name = pck.inc_cmd_name_map.get(&(cmd_no as u32)).cloned();
            (pck.inc_cmds.len(), inc_target, inc_name)
        };

        if cmd_no < inc_cmd_cnt {
            let target = inc_target.ok_or_else(|| {
                anyhow!(
                    "include user command {} is missing from Scene.pck inc_cmds",
                    cmd_no
                )
            })?;
            if target.scn_no < 0 || target.offset < 0 {
                bail!(
                    "invalid include user command target: cmd_no={} name={} scn_no={} offset={}",
                    cmd_no,
                    inc_name.as_deref().unwrap_or("<unknown>"),
                    target.scn_no,
                    target.offset
                );
            }
            return Ok(ResolvedUserCommand {
                encoded_no: cmd_no,
                name: inc_name.unwrap_or_else(|| format!("<include-command-{cmd_no}>")),
                target_scene_no: target.scn_no as usize,
                target_offset: target.offset as usize,
                include_command: true,
            });
        }

        let local_cmd_no = cmd_no - inc_cmd_cnt;
        let (target_offset, name) = if self.current_scene_no == Some(requested_scene_no) {
            let target_offset = self.stream.scn_cmd_offset(local_cmd_no)?;
            let name = self
                .user_cmd_names
                .get(&(local_cmd_no as u32))
                .cloned()
                .unwrap_or_else(|| format!("<scene-command-{local_cmd_no}>"));
            (target_offset, name)
        } else {
            let target_stream = self.cached_scene_stream(requested_scene_no)?;
            let target_offset = target_stream.scn_cmd_offset(local_cmd_no)?;
            let name = target_stream
                .scn_cmd_name_map
                .get(&(local_cmd_no as u32))
                .cloned()
                .unwrap_or_else(|| format!("<scene-command-{local_cmd_no}>"));
            (target_offset, name)
        };

        Ok(ResolvedUserCommand {
            encoded_no: cmd_no,
            name,
            target_scene_no: requested_scene_no,
            target_offset,
            include_command: false,
        })
    }

    fn enter_resolved_user_command(
        &mut self,
        command: &ResolvedUserCommand,
        ret_form: i32,
        call_args: &[Value],
        excall_proc: bool,
        frame_action_proc: bool,
    ) -> Result<bool> {
        if self.current_scene_no == Some(command.target_scene_no) {
            self.enter_current_scene_user_cmd_proc_at_offset(
                command.target_offset,
                ret_form,
                call_args,
                excall_proc,
                frame_action_proc,
            )
        } else {
            self.enter_scene_user_cmd_at_scene_offset_ex(
                command.target_scene_no,
                command.target_offset,
                call_args,
                ret_form,
                excall_proc,
                frame_action_proc,
            )
        }
    }

    fn run_scene_user_cmd_inline_at_cached_scene_offset(
        &mut self,
        target_scene_no: usize,
        cmd_name: &str,
        target_offset: usize,
        call_args: &[Value],
        ret_form: i32,
        preserve_return_pc: bool,
        frame_action_proc: bool,
    ) -> Result<bool> {
        let target_stream = self.cached_scene_stream(target_scene_no)?;
        if target_offset > target_stream.scn.len() {
            bail!(
                "scene_pck: user command offset out of bounds: cmd={} scn_no={} offset=0x{:x} scn_len=0x{:x}",
                cmd_name,
                target_scene_no,
                target_offset,
                target_stream.scn.len()
            );
        }
        let (target_call_cmd_names, target_scene_name) = {
            let pck = self
                .scene_pck_cache
                .as_ref()
                .expect("scene pck cache initialized");
            (
                pck.inc_cmd_name_map.clone(),
                pck.find_scene_name(target_scene_no).map(ToOwned::to_owned),
            )
        };

        let saved_stream = std::mem::replace(&mut self.stream, target_stream);
        let target_user_cmd_names = self.stream.scn_cmd_name_map.clone();
        let saved_user_cmd_names =
            std::mem::replace(&mut self.user_cmd_names, target_user_cmd_names);
        let saved_call_cmd_names =
            std::mem::replace(&mut self.call_cmd_names, target_call_cmd_names);
        let saved_current_scene_no = self.current_scene_no;
        let saved_current_scene_name = self.current_scene_name.clone();
        let saved_current_line_no = self.current_line_no;
        let saved_ctx_scene_no = self.ctx.current_scene_no;
        let saved_ctx_scene_name = self.ctx.current_scene_name.clone();
        let saved_ctx_line_no = self.ctx.current_line_no;
        let saved_halted = self.halted;
        let saved_user_props = self.enter_cross_scene_user_prop_scope();

        self.current_scene_no = Some(target_scene_no);
        self.activate_scene_user_prop_scope(target_scene_no);
        self.current_scene_name = target_scene_name;
        self.current_line_no = -1;
        self.ctx.current_scene_no = Some(target_scene_no as i64);
        self.ctx.current_scene_name = self.current_scene_name.clone();
        self.ctx.current_line_no = -1;

        let target_return_pc = if preserve_return_pc {
            saved_stream.get_prg_cntr()
        } else {
            self.stream.scn.len()
        };
        let result = self.run_user_cmd_inline_at_offset(
            cmd_name,
            target_offset,
            target_return_pc,
            None,
            None,
            ret_form,
            call_args,
            frame_action_proc,
        );

        // Save the target scene's local properties while current_scene_no still
        // identifies it, then reactivate the caller's resident scene scope.
        self.restore_cross_scene_user_prop_scope(saved_user_props);
        self.stream = saved_stream;
        self.user_cmd_names = saved_user_cmd_names;
        self.call_cmd_names = saved_call_cmd_names;
        self.current_scene_no = saved_current_scene_no;
        if let Some(scene_no) = saved_current_scene_no {
            self.activate_scene_user_prop_scope(scene_no);
        }
        self.current_scene_name = saved_current_scene_name;
        self.current_line_no = saved_current_line_no;
        self.ctx.current_scene_no = saved_ctx_scene_no;
        self.ctx.current_scene_name = saved_ctx_scene_name;
        self.ctx.current_line_no = saved_ctx_line_no;
        self.halted = saved_halted;
        result
    }

    fn run_scene_user_cmd_inline(
        &mut self,
        scn_name: Option<&str>,
        cmd_name: &str,
        call_args: &[Value],
        ret_form: i32,
        frame_action_proc: bool,
    ) -> Result<bool> {
        if frame_action_proc {
            return self.run_scene_user_cmd_frame_action_proc(scn_name, cmd_name, call_args);
        }

        let Some(requested_scene_no) = self.requested_user_command_scene_no(scn_name)? else {
            return Ok(false);
        };
        let Some(command) = self.resolve_user_command_by_name(requested_scene_no, cmd_name)? else {
            if crate::perf_flags::is_set("SIGLUS_TRACE_FRAME_ACTION_CALL") {
                eprintln!(
                    "[SG_FRAME_ACTION_CALL] user command not found: requested_scene={} scn_name={:?} cmd={}",
                    requested_scene_no, scn_name, cmd_name
                );
            }
            return Ok(false);
        };

        if self.current_scene_no == Some(command.target_scene_no) {
            let return_pc = self.stream.get_prg_cntr();
            return self.run_user_cmd_inline_at_offset(
                &command.name,
                command.target_offset,
                return_pc,
                None,
                Some(return_pc),
                ret_form,
                call_args,
                false,
            );
        }

        self.run_scene_user_cmd_inline_at_cached_scene_offset(
            command.target_scene_no,
            &command.name,
            command.target_offset,
            call_args,
            ret_form,
            false,
            false,
        )
    }

    fn run_scene_user_cmd_frame_action_proc(
        &mut self,
        scn_name: Option<&str>,
        cmd_name: &str,
        call_args: &[Value],
    ) -> Result<bool> {
        let Some(requested_scene_no) = self.requested_user_command_scene_no(scn_name)? else {
            return Ok(false);
        };
        let Some(command) = self.resolve_user_command_by_name(requested_scene_no, cmd_name)? else {
            if crate::perf_flags::is_set("SIGLUS_TRACE_FRAME_ACTION_CALL") {
                eprintln!(
                    "[SG_FRAME_ACTION_CALL] user command not found: requested_scene={} scn_name={:?} cmd={}",
                    requested_scene_no, scn_name, cmd_name
                );
            }
            return Ok(false);
        };
        // Defer the expensive full interpreter-state capture until a command
        // actually resolves: extern/native builtins missing from this VM
        // resolve to None and used to pay capture+restore per frame-action
        // invocation for nothing (dominant frame cost in particle scenes).
        let saved_exec = self.capture_interpreter_exec_state();
        let saved_scene_no = self.current_scene_no;
        let saved_scene_stack_len = self.scene_stack.len();
        let saved_call_depth = self.call_stack.len();
        // Frame actions are an independent nested SCRIPT proc in the original
        // engine and continue after the main scenario proc has returned.
        // Preserve the caller's halted bit in saved_exec, but do not let it
        // abort this callback after its first opcode.
        self.halted = false;
        match self.enter_resolved_user_command(&command, self.cfg.fm_void, call_args, false, true) {
            Ok(true) => {}
            result => {
                self.restore_interpreter_exec_state(saved_exec);
                return result;
            }
        }

        if crate::perf_flags::is_set("SIGLUS_TRACE_FRAME_ACTION_CALL") {
            eprintln!(
                "[SG_FRAME_ACTION_CALL] proc enter cmd={} scene={:?} depth={} args={:?}",
                cmd_name,
                self.current_scene_no,
                self.call_stack.len(),
                call_args
            );
        }

        let mut completed_by_return = false;
        let mut stopped_at_proc_boundary = false;
        let mut stopped_at_wait_boundary = false;
        let mut run_error = None;
        // Default bound: a frame-action callback is a per-frame hook, not a
        // batch job. Engine-native particle/system callbacks compiled to script
        // can spiral into 50k+ interpreted sub-steps per invocation and stall
        // the whole frame; cap them so one callback degrades gracefully
        // (partial update this frame) instead of starving presentation.
        // SIGLUS_FRAME_ACTION_MAX_STEPS overrides; 0 = unlimited.
        let max_steps = crate::perf_flags::value("SIGLUS_FRAME_ACTION_MAX_STEPS")
            .map(|s| s.to_string())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(8_000);
        let mut steps: u64 = 0;
        loop {
            let wait_generation_before_step = self.ctx.wait.block_generation();
            let proc_generation_before_step = self.ctx.proc_generation();
            let running = match self.step_inner(false) {
                Ok(v) => v,
                Err(e) => {
                    run_error = Some(e);
                    break;
                }
            };
            if self.current_scene_no == saved_scene_no
                && self.scene_stack.len() == saved_scene_stack_len
                && self.call_stack.len() == saved_call_depth
            {
                completed_by_return = true;
                break;
            }
            if self.halted || !running {
                break;
            }
            if self.ctx.proc_generation() != proc_generation_before_step {
                stopped_at_proc_boundary = true;
                break;
            }
            if self.ctx.wait.block_generation() != wait_generation_before_step
                && self.ctx.wait_poll()
            {
                stopped_at_wait_boundary = true;
                break;
            }
            steps = steps.saturating_add(1);
            if max_steps > 0 && steps >= max_steps {
                run_error = Some(anyhow!(
                    "frame_action user command exceeded SIGLUS_FRAME_ACTION_MAX_STEPS: cmd={} scene={:?}",
                    cmd_name,
                    scn_name
                ));
                break;
            }
        }

        // A frame-action user command is invoked from the frame phase, not from
        // the main SCRIPT proc.  Original Siglus runs it synchronously via
        // tnm_proc_script(), and CD_RETURN with frame_action_flag exits that
        // recursive script loop.  Even when the callback hits a VM error, the
        // caller lexer/call stack must not be left inside the callback body;
        // otherwise the next frame continues at the failed callback PC and can
        // run into command padding / CD_NONE.
        let restore_callback_lexer = self.current_scene_no == saved_scene_no || run_error.is_some();
        if restore_callback_lexer {
            if crate::perf_flags::is_set("SIGLUS_TRACE_FRAME_ACTION_CALL") {
                eprintln!(
                    "[SG_FRAME_ACTION_CALL] proc exit cmd={} scene={:?} completed={} proc_boundary={} wait_boundary={} error={} restoring caller lexer state",
                    cmd_name,
                    scn_name,
                    completed_by_return,
                    stopped_at_proc_boundary,
                    stopped_at_wait_boundary,
                    run_error.is_some()
                );
            }
            self.restore_interpreter_exec_state(saved_exec);
        }

        if let Some(e) = run_error {
            return Err(e);
        }

        Ok(true)
    }

    fn enter_current_scene_user_cmd_proc_at_offset(
        &mut self,
        offset: usize,
        ret_form: i32,
        call_args: &[Value],
        excall_proc: bool,
        frame_action_proc: bool,
    ) -> Result<bool> {
        let return_pc = self.stream.get_prg_cntr();
        let depth = self.call_stack.len();
        let Some(caller) = self.call_stack.last_mut() else {
            return Ok(false);
        };
        if crate::perf_flags::is_set("SIGLUS_TRACE_CALL_RETURN_PC") {
            eprintln!(
                "[SG_CALL_PC] proc-call set depth={} offset=0x{:x} return_pc=0x{:x} old=0x{:x} frame_action={}",
                depth, offset, return_pc, caller.return_pc, frame_action_proc
            );
        }
        caller.return_pc = return_pc;
        caller.return_scene_no = self.current_scene_no;
        caller.return_scene_name = self.current_scene_name.clone();
        caller.return_line_no = self.current_line_no;
        caller.ret_form = ret_form;
        for arg in call_args {
            self.push_call_arg_value(arg);
        }
        self.call_stack.push(self.make_call_frame(
            self.cfg.fm_void,
            excall_proc,
            frame_action_proc,
            call_args.len(),
            None,
        ));
        self.stream.set_prg_cntr(offset)?;
        if excall_proc {
            self.mark_excall_script_proc_requested();
        }
        Ok(true)
    }

    fn enter_scene_user_cmd_at_scene_offset_ex(
        &mut self,
        target_scene_no: usize,
        target_offset: usize,
        call_args: &[Value],
        ret_form: i32,
        ex_call_proc: bool,
        frame_action_proc: bool,
    ) -> Result<bool> {
        let target_stream = self.cached_scene_stream(target_scene_no)?;
        if target_offset > target_stream.scn.len() {
            bail!(
                "scene_pck: user command offset out of bounds: scn_no={} offset=0x{:x} scn_len=0x{:x}",
                target_scene_no,
                target_offset,
                target_stream.scn.len()
            );
        }

        let saved = SceneExecFrame {
            stream: self.stream.clone(),
            user_cmd_names: self.user_cmd_names.clone(),
            call_cmd_names: self.call_cmd_names.clone(),
            int_stack: std::mem::take(&mut self.int_stack),
            str_stack: std::mem::take(&mut self.str_stack),
            element_points: std::mem::take(&mut self.element_points),
            call_stack: std::mem::take(&mut self.call_stack),
            gosub_return_stack: std::mem::take(&mut self.gosub_return_stack),
            user_props: self.enter_cross_scene_user_prop_scope(),
            current_scene_no: self.current_scene_no,
            current_scene_name: self.current_scene_name.clone(),
            current_line_no: self.current_line_no,
            ret_form,
            excall_proc: ex_call_proc,
            frame_hook_proc: false,
        };
        self.scene_stack.push(saved);

        self.stream = target_stream;
        self.user_cmd_names = self.stream.scn_cmd_name_map.clone();
        self.call_cmd_names = self
            .scene_pck_cache
            .as_ref()
            .expect("scene pck cache initialized")
            .inc_cmd_name_map
            .clone();
        self.current_scene_no = Some(target_scene_no);
        self.activate_scene_user_prop_scope(target_scene_no);
        self.current_scene_name = self
            .scene_pck_cache
            .as_ref()
            .expect("scene pck cache initialized")
            .find_scene_name(target_scene_no)
            .map(ToOwned::to_owned);
        self.current_line_no = -1;
        self.ctx.current_scene_no = Some(target_scene_no as i64);
        self.ctx.current_scene_name = self.current_scene_name.clone();
        self.ctx.current_line_no = -1;

        for arg in call_args {
            self.push_call_arg_value(arg);
        }
        self.call_stack.push(self.make_call_frame(
            self.cfg.fm_void,
            ex_call_proc,
            frame_action_proc,
            call_args.len(),
            None,
        ));
        self.stream.set_prg_cntr(target_offset)?;
        if ex_call_proc {
            self.mark_excall_script_proc_requested();
        }
        Ok(true)
    }

    fn enter_scene_user_cmd_call(
        &mut self,
        scn_name: Option<&str>,
        cmd_name: &str,
        call_args: &[Value],
    ) -> Result<bool> {
        let Some(requested_scene_no) = self.requested_user_command_scene_no(scn_name)? else {
            return Ok(false);
        };
        let Some(command) = self.resolve_user_command_by_name(requested_scene_no, cmd_name)? else {
            if crate::perf_flags::is_set("SG_DEBUG") {
                eprintln!(
                    "[SG_DEBUG][BUTTON] user command not found for ex-call: requested_scene={} scn_name={:?} cmd={}",
                    requested_scene_no, scn_name, cmd_name
                );
            }
            return Ok(false);
        };

        if crate::perf_flags::is_set("SG_DEBUG") {
            eprintln!(
                "[SG_DEBUG][BUTTON] enter user command requested_scene={} target_scene={} cmd={} encoded_no={} include={} offset=0x{:x}",
                requested_scene_no,
                command.target_scene_no,
                command.name.as_str(),
                command.encoded_no,
                command.include_command,
                command.target_offset
            );
        }
        self.enter_resolved_user_command(&command, self.cfg.fm_void, call_args, true, false)
    }

    fn enter_current_scene_user_cmd_at_offset(
        &mut self,
        offset: usize,
        call_args: &[Value],
    ) -> Result<bool> {
        self.enter_current_scene_user_cmd_proc_at_offset(
            offset,
            self.cfg.fm_void,
            call_args,
            true,
            false,
        )
    }

    fn enter_scene_user_cmd_at_scene_offset(
        &mut self,
        target_scene_no: usize,
        target_offset: usize,
        call_args: &[Value],
    ) -> Result<bool> {
        self.enter_scene_user_cmd_at_scene_offset_ex(
            target_scene_no,
            target_offset,
            call_args,
            self.cfg.fm_void,
            true,
            false,
        )
    }

    fn run_current_scene_user_cmd_inline(
        &mut self,
        cmd_name: &str,
        call_args: &[Value],
    ) -> Result<bool> {
        self.run_scene_user_cmd_inline(None, cmd_name, call_args, self.cfg.fm_void, false)
    }

    fn run_scene_user_cmd_inline_at_scene_offset(
        &mut self,
        pck: &ScenePck,
        target_scene_no: usize,
        cmd_name: &str,
        target_offset: usize,
        call_args: &[Value],
        preserve_return_pc: bool,
        frame_action_proc: bool,
    ) -> Result<bool> {
        let chunk = pck.scn_data_slice(target_scene_no)?;
        let chunk_leaked: &'static [u8] = Box::leak(chunk.to_vec().into_boxed_slice());
        let target_stream: SceneStream<'a> =
            SceneStream::new_with_string_codec(chunk_leaked, pck.string_codec)?;
        if target_offset > target_stream.scn.len() {
            bail!(
                "scene_pck: user command offset out of bounds: cmd={} scn_no={} offset=0x{:x} scn_len=0x{:x}",
                cmd_name,
                target_scene_no,
                target_offset,
                target_stream.scn.len()
            );
        }

        let saved_stream = std::mem::replace(&mut self.stream, target_stream);
        let target_user_cmd_names = self.stream.scn_cmd_name_map.clone();
        let target_call_cmd_names = pck.inc_cmd_name_map.clone();
        let saved_user_cmd_names =
            std::mem::replace(&mut self.user_cmd_names, target_user_cmd_names);
        let saved_call_cmd_names =
            std::mem::replace(&mut self.call_cmd_names, target_call_cmd_names);
        let saved_current_scene_no = self.current_scene_no;
        let saved_current_scene_name = self.current_scene_name.clone();
        let saved_current_line_no = self.current_line_no;
        let saved_ctx_scene_no = self.ctx.current_scene_no;
        let saved_ctx_scene_name = self.ctx.current_scene_name.clone();
        let saved_ctx_line_no = self.ctx.current_line_no;
        let saved_halted = self.halted;
        let saved_user_props = self.enter_cross_scene_user_prop_scope();

        self.current_scene_no = Some(target_scene_no);
        self.activate_scene_user_prop_scope(target_scene_no);
        self.current_scene_name = pck.find_scene_name(target_scene_no).map(ToOwned::to_owned);
        self.current_line_no = -1;
        self.ctx.current_scene_no = Some(target_scene_no as i64);
        self.ctx.current_scene_name = self.current_scene_name.clone();
        self.ctx.current_line_no = -1;

        let target_return_pc = if preserve_return_pc {
            saved_stream.get_prg_cntr()
        } else {
            self.stream.scn.len()
        };
        let result = self.run_user_cmd_inline_at_offset(
            cmd_name,
            target_offset,
            target_return_pc,
            None,
            None,
            self.cfg.fm_void,
            call_args,
            frame_action_proc,
        );

        // Save the target scene's local properties while current_scene_no still
        // identifies it, then reactivate the caller's resident scene scope.
        self.restore_cross_scene_user_prop_scope(saved_user_props);
        self.stream = saved_stream;
        self.user_cmd_names = saved_user_cmd_names;
        self.call_cmd_names = saved_call_cmd_names;
        self.current_scene_no = saved_current_scene_no;
        if let Some(scene_no) = saved_current_scene_no {
            self.activate_scene_user_prop_scope(scene_no);
        }
        self.current_scene_name = saved_current_scene_name;
        self.current_line_no = saved_current_line_no;
        self.ctx.current_scene_no = saved_ctx_scene_no;
        self.ctx.current_scene_name = saved_ctx_scene_name;
        self.ctx.current_line_no = saved_ctx_line_no;
        self.halted = saved_halted;
        result
    }

    fn collect_object_frame_action_work_recursive(
        obj: &crate::runtime::globals::ObjectState,
        stage_idx: i64,
        obj_idx: usize,
        object_chain: Vec<i32>,
        out: &mut Vec<FrameActionWork>,
    ) {
        let fa = &obj.frame_action;
        if !fa.cmd_name.is_empty() {
            let mut frame_action_chain = object_chain.clone();
            frame_action_chain.push(crate::runtime::forms::codes::elm_value::OBJECT_FRAME_ACTION);
            out.push(FrameActionWork {
                stage_idx,
                obj_idx,
                ch_idx: None,
                global_form_id: None,
                object_chain: Some(object_chain.clone()),
                frame_action_chain: Some(frame_action_chain),
                scn_name: fa.scn_name.clone(),
                cmd_name: fa.cmd_name.clone(),
                args: fa.args.clone(),
                count: fa.counter.get_count(),
                end_time: fa.end_time,
            });
        }
        for (ch_idx, ch) in obj.frame_action_ch.iter().enumerate() {
            if !ch.cmd_name.is_empty() {
                let mut frame_action_chain = object_chain.clone();
                frame_action_chain
                    .push(crate::runtime::forms::codes::elm_value::OBJECT_FRAME_ACTION_CH);
                frame_action_chain.push(crate::runtime::forms::codes::ELM_ARRAY);
                frame_action_chain.push(ch_idx as i32);
                out.push(FrameActionWork {
                    stage_idx,
                    obj_idx,
                    ch_idx: Some(ch_idx),
                    global_form_id: None,
                    object_chain: Some(object_chain.clone()),
                    frame_action_chain: Some(frame_action_chain),
                    scn_name: ch.scn_name.clone(),
                    cmd_name: ch.cmd_name.clone(),
                    args: ch.args.clone(),
                    count: ch.counter.get_count(),
                    end_time: ch.end_time,
                });
            }
        }
        for (child_idx, child) in obj.runtime.child_objects.iter().enumerate() {
            // CHILD object lists are initialized with use_ini=false in C++;
            // every allocated child slot therefore has use_flag=true even when
            // its current type is NONE.  Recurse over the list itself instead
            // of treating ObjectState::used as C_elm_object::is_use().
            let mut child_chain = object_chain.clone();
            child_chain.push(crate::runtime::forms::codes::elm_value::OBJECT_CHILD);
            child_chain.push(crate::runtime::forms::codes::ELM_ARRAY);
            child_chain.push(child_idx as i32);
            Self::collect_object_frame_action_work_recursive(
                child,
                stage_idx,
                child_idx,
                child_chain,
                out,
            );
        }
    }

    fn object_child_from_chain_mut<'b>(
        mut obj: &'b mut crate::runtime::globals::ObjectState,
        object_chain: &[i32],
        mut pos: usize,
        elm_array: i32,
    ) -> Option<&'b mut crate::runtime::globals::ObjectState> {
        while pos + 2 < object_chain.len() {
            let op = object_chain[pos];
            if op != crate::runtime::forms::codes::elm_value::OBJECT_CHILD {
                break;
            }
            if object_chain[pos + 1] != elm_array
                && object_chain[pos + 1] != crate::runtime::forms::codes::ELM_ARRAY
            {
                return None;
            }
            let child_idx = object_chain[pos + 2].max(0) as usize;
            obj = obj.runtime.child_objects.get_mut(child_idx)?;
            pos += 3;
        }
        Some(obj)
    }

    fn object_from_frame_action_chain_mut<'b>(
        objects: &'b mut [crate::runtime::globals::ObjectState],
        object_chain: &[i32],
        elm_array: i32,
    ) -> Option<&'b mut crate::runtime::globals::ObjectState> {
        if object_chain.len() < 6 || object_chain[1] != elm_array || object_chain[4] != elm_array {
            return None;
        }
        let obj = objects.get_mut(object_chain[5].max(0) as usize)?;
        Self::object_child_from_chain_mut(obj, object_chain, 6, elm_array)
    }

    fn object_from_mwnd_frame_action_chain_mut<'b>(
        mwnds: &'b mut [crate::runtime::globals::MwndState],
        object_chain: &[i32],
        elm_array: i32,
    ) -> Option<&'b mut crate::runtime::globals::ObjectState> {
        if object_chain.len() < 9
            || object_chain[1] != elm_array
            || object_chain[4] != elm_array
            || object_chain[7] != elm_array
        {
            return None;
        }
        if object_chain[3] != crate::runtime::forms::codes::elm_value::STAGE_MWND {
            return None;
        }
        let mwnd_idx = object_chain[5].max(0) as usize;
        let selector = object_chain[6];
        let obj_idx = object_chain[8].max(0) as usize;
        let mwnd = mwnds.get_mut(mwnd_idx)?;
        if selector == crate::runtime::forms::codes::elm_value::MWND_BUTTON {
            let obj = mwnd.button_list.get_mut(obj_idx)?;
            return Self::object_child_from_chain_mut(obj, object_chain, 9, elm_array);
        }
        if selector == crate::runtime::forms::codes::elm_value::MWND_FACE {
            let obj = mwnd.face_list.get_mut(obj_idx)?;
            return Self::object_child_from_chain_mut(obj, object_chain, 9, elm_array);
        }
        if selector == crate::runtime::forms::codes::elm_value::MWND_OBJECT {
            let obj = mwnd.object_list.get_mut(obj_idx)?;
            return Self::object_child_from_chain_mut(obj, object_chain, 9, elm_array);
        }
        None
    }

    fn object_from_btnselitem_frame_action_chain_mut<'b>(
        items: &'b mut [crate::runtime::globals::BtnSelItemState],
        object_chain: &[i32],
        elm_array: i32,
    ) -> Option<&'b mut crate::runtime::globals::ObjectState> {
        if object_chain.len() < 9
            || object_chain[1] != elm_array
            || object_chain[4] != elm_array
            || object_chain[7] != elm_array
            || object_chain[3] != crate::runtime::forms::codes::elm_value::STAGE_BTNSELITEM
            || object_chain[6] != crate::runtime::forms::codes::elm_value::BTNSELITEM_OBJECT
        {
            return None;
        }
        let item_idx = object_chain[5].max(0) as usize;
        let obj_idx = object_chain[8].max(0) as usize;
        let obj = items.get_mut(item_idx)?.object_list.get_mut(obj_idx)?;
        Self::object_child_from_chain_mut(obj, object_chain, 9, elm_array)
    }

    fn with_frame_action_mut<R>(
        &mut self,
        item: &FrameActionWork,
        f: impl FnOnce(&mut crate::runtime::globals::ObjectFrameActionState) -> R,
    ) -> Option<R> {
        if item.stage_idx < 0 {
            let form_id = item.global_form_id?;
            if let Some(idx) = item.ch_idx {
                let list = self.ctx.globals.frame_action_lists.get_mut(&form_id)?;
                return list.get_mut(idx).map(f);
            }
            return self.ctx.globals.frame_actions.get_mut(&form_id).map(f);
        }

        let chain = item.object_chain.as_ref()?;
        if chain.len() < 6 {
            return None;
        }
        let stage_idx = chain[2] as i64;
        let elm_array = self.ctx.ids.elm_array;
        // A frame-action element chain is owned by exactly one stage form.
        // EXCALL uses the synthetic stage form (normal ^ 0x4000); walking every
        // stage form can silently bind an EXCALL callback to the normal stage
        // when both happen to contain the same object index.
        let form_id = chain.first().copied()? as u32;
        let Some(st) = self.ctx.globals.stage_forms.get_mut(&form_id) else {
            return None;
        };
        {
            let obj = if chain.get(3).copied()
                == Some(crate::runtime::forms::codes::elm_value::STAGE_MWND)
            {
                let Some(mwnds) = st.mwnd_lists.get_mut(&stage_idx) else {
                    return None;
                };
                let Some(obj) =
                    Self::object_from_mwnd_frame_action_chain_mut(mwnds, chain, elm_array)
                else {
                    return None;
                };
                obj
            } else if chain.get(3).copied()
                == Some(crate::runtime::forms::codes::elm_value::STAGE_BTNSELITEM)
            {
                let Some(items) = st.btnselitem_lists.get_mut(&stage_idx) else {
                    return None;
                };
                let Some(obj) =
                    Self::object_from_btnselitem_frame_action_chain_mut(items, chain, elm_array)
                else {
                    return None;
                };
                obj
            } else {
                let Some(objects) = st.object_lists.get_mut(&stage_idx) else {
                    return None;
                };
                let Some(obj) = Self::object_from_frame_action_chain_mut(objects, chain, elm_array)
                else {
                    return None;
                };
                obj
            };
            if let Some(idx) = item.ch_idx {
                return obj.frame_action_ch.get_mut(idx).map(f);
            }
            Some(f(&mut obj.frame_action))
        }
    }

    fn begin_frame_action_finish(
        &mut self,
        item: &FrameActionWork,
    ) -> Option<(String, Vec<Value>)> {
        self.with_frame_action_mut(item, |fa| {
            if fa.cmd_name.is_empty() || fa.end_time < 0 {
                return None;
            }
            if fa.counter.get_count() < fa.end_time {
                return None;
            }

            let cmd_name = fa.cmd_name.clone();
            let args = fa.args.clone();
            let final_count = if fa.end_time == -1 { 0 } else { fa.end_time };
            fa.counter.set_count(final_count);
            fa.scn_name.clear();
            fa.cmd_name.clear();
            fa.end_flag = true;
            Some((cmd_name, args))
        })?
    }

    fn end_frame_action_finish(&mut self, item: &FrameActionWork) {
        let _ = self.with_frame_action_mut(item, |fa| {
            // Original C_elm_frame_action::finish only drops the end-action flag
            // after the callback. It must not wipe a new frame action that may
            // have been started by that callback.
            fa.end_flag = false;
        });
    }

    fn make_frame_action_call_args(
        frame_action_chain: Option<&Vec<i32>>,
        object_chain: Option<&Vec<i32>>,
        args: &[Value],
    ) -> Vec<Value> {
        let mut call_args = Vec::with_capacity(args.len() + 2);
        if let Some(frame_action_chain) = frame_action_chain {
            call_args.push(Value::Element(frame_action_chain.clone()));
        }
        if let Some(object_chain) = object_chain {
            call_args.push(Value::Element(object_chain.clone()));
        }
        call_args.extend(args.iter().cloned());
        call_args
    }

    fn runtime_slot_from_object_children(
        mut obj: &mut crate::runtime::globals::ObjectState,
        fallback_slot: usize,
        chain: &[i32],
        mut pos: usize,
        elm_array: i32,
        next_slot: &mut usize,
    ) -> usize {
        let object_child = crate::runtime::forms::codes::elm_value::OBJECT_CHILD;
        let mut slot = obj.runtime_slot_or(fallback_slot);
        while pos + 2 < chain.len() {
            if chain[pos] == object_child
                && (chain[pos + 1] == elm_array
                    || chain[pos + 1] == crate::runtime::forms::codes::ELM_ARRAY)
            {
                let child_idx = chain[pos + 2].max(0) as usize;
                if obj.runtime.child_objects.len() <= child_idx {
                    obj.runtime
                        .child_objects
                        .resize_with(child_idx + 1, crate::runtime::globals::ObjectState::default);
                }
                let child = &mut obj.runtime.child_objects[child_idx];
                slot = child.ensure_runtime_slot(next_slot);
                obj = child;
                pos += 3;
            } else {
                pos += 1;
            }
        }
        slot
    }

    fn runtime_slot_from_object_chain(
        &mut self,
        stage_idx: i64,
        fallback_obj_idx: usize,
        chain: &[i32],
    ) -> usize {
        let stage_form = chain
            .first()
            .copied()
            .filter(|v| *v >= 0)
            .map(|v| v as u32)
            .unwrap_or(self.ctx.ids.form_global_stage);
        let elm_array = if self.ctx.ids.elm_array != 0 {
            self.ctx.ids.elm_array
        } else {
            crate::runtime::forms::codes::ELM_ARRAY
        };

        let Some(st) = self.ctx.globals.stage_forms.get_mut(&stage_form) else {
            return fallback_obj_idx;
        };
        let nested_slot_base = st.backend_slot_base + 100_000;
        let next_slot = st
            .next_nested_object_slot
            .entry(stage_idx)
            .or_insert(nested_slot_base);

        if chain.get(3).copied() == Some(crate::runtime::forms::codes::elm_value::STAGE_MWND)
            && chain.len() >= 9
        {
            let mwnd_idx = chain.get(5).copied().unwrap_or(0).max(0) as usize;
            let selector = chain.get(6).copied().unwrap_or(0);
            let obj_idx = chain
                .get(8)
                .copied()
                .unwrap_or(fallback_obj_idx as i32)
                .max(0) as usize;
            let Some(mwnds) = st.mwnd_lists.get_mut(&stage_idx) else {
                return obj_idx;
            };
            let Some(mwnd) = mwnds.get_mut(mwnd_idx) else {
                return obj_idx;
            };
            if selector == crate::runtime::forms::codes::elm_value::MWND_BUTTON {
                let Some(obj) = mwnd.button_list.get_mut(obj_idx) else {
                    return obj_idx;
                };
                return Self::runtime_slot_from_object_children(
                    obj, obj_idx, chain, 9, elm_array, next_slot,
                );
            }
            if selector == crate::runtime::forms::codes::elm_value::MWND_FACE {
                let Some(obj) = mwnd.face_list.get_mut(obj_idx) else {
                    return obj_idx;
                };
                return Self::runtime_slot_from_object_children(
                    obj, obj_idx, chain, 9, elm_array, next_slot,
                );
            }
            if selector == crate::runtime::forms::codes::elm_value::MWND_OBJECT {
                let Some(obj) = mwnd.object_list.get_mut(obj_idx) else {
                    return obj_idx;
                };
                return Self::runtime_slot_from_object_children(
                    obj, obj_idx, chain, 9, elm_array, next_slot,
                );
            }
            return obj_idx;
        }

        if chain.get(3).copied() == Some(crate::runtime::forms::codes::STAGE_ELM_BTNSELITEM)
            && chain.len() >= 9
            && chain.get(6).copied() == Some(crate::runtime::forms::codes::ELM_BTNSELITEM_OBJECT)
        {
            let item_idx = chain.get(5).copied().unwrap_or(0).max(0) as usize;
            let obj_idx = chain
                .get(8)
                .copied()
                .unwrap_or(fallback_obj_idx as i32)
                .max(0) as usize;
            let Some(items) = st.btnselitem_lists.get_mut(&stage_idx) else {
                return obj_idx;
            };
            let Some(item) = items.get_mut(item_idx) else {
                return obj_idx;
            };
            let Some(obj) = item.object_list.get_mut(obj_idx) else {
                return obj_idx;
            };
            return Self::runtime_slot_from_object_children(
                obj, obj_idx, chain, 9, elm_array, next_slot,
            );
        }

        let top_idx = chain
            .get(5)
            .copied()
            .unwrap_or(fallback_obj_idx as i32)
            .max(0) as usize;
        let Some(list) = st.object_lists.get_mut(&stage_idx) else {
            return top_idx;
        };
        if top_idx >= list.len() {
            return top_idx;
        }
        let obj = &mut list[top_idx];
        Self::runtime_slot_from_object_children(obj, top_idx, chain, 6, elm_array, next_slot)
    }

    fn set_frame_action_current_object(
        &mut self,
        item: &FrameActionWork,
    ) -> (Option<(i64, usize)>, Option<Vec<i32>>) {
        let prev_target = self.ctx.globals.current_stage_object;
        let prev_chain = self.ctx.globals.current_object_chain.clone();
        if let Some(chain) = item.object_chain.clone() {
            let top_idx = chain.get(5).copied().unwrap_or(item.obj_idx as i32).max(0) as usize;
            let runtime_slot = self.runtime_slot_from_object_chain(item.stage_idx, top_idx, &chain);
            self.ctx.globals.current_stage_object = Some((item.stage_idx, runtime_slot));
            self.ctx.globals.current_object_chain = Some(chain);
        } else {
            self.ctx.globals.current_stage_object = None;
            self.ctx.globals.current_object_chain = None;
        }
        (prev_target, prev_chain)
    }

    fn restore_frame_action_current_object(
        &mut self,
        prev_target: Option<(i64, usize)>,
        prev_chain: Option<Vec<i32>>,
    ) {
        self.ctx.globals.current_stage_object = prev_target;
        self.ctx.globals.current_object_chain = prev_chain;
    }

    fn frame_action_work_from_pending_finish(
        &self,
        pending: &PendingFrameActionFinish,
    ) -> FrameActionWork {
        let object_chain = pending.object_chain.clone();
        let (stage_idx, obj_idx) = object_chain
            .as_ref()
            .and_then(|chain| {
                if chain.len() >= 6 {
                    Some((chain[2] as i64, chain[5].max(0) as usize))
                } else {
                    None
                }
            })
            .unwrap_or((-1, usize::MAX));

        let ch_idx = if let Some(chain) = object_chain.as_ref() {
            let base = chain.len();
            if pending.frame_action_chain.len() >= base + 3
                && pending.frame_action_chain[base]
                    == crate::runtime::forms::codes::elm_value::OBJECT_FRAME_ACTION_CH
                && pending.frame_action_chain[base + 1] == crate::runtime::forms::codes::ELM_ARRAY
            {
                Some(pending.frame_action_chain[base + 2].max(0) as usize)
            } else {
                None
            }
        } else if pending.frame_action_chain.len() >= 3
            && pending.frame_action_chain[1] == crate::runtime::forms::codes::ELM_ARRAY
        {
            Some(pending.frame_action_chain[2].max(0) as usize)
        } else {
            None
        };

        let global_form_id = if object_chain.is_none() {
            pending
                .frame_action_chain
                .first()
                .copied()
                .map(|v| v as u32)
        } else {
            None
        };

        FrameActionWork {
            stage_idx,
            obj_idx,
            ch_idx,
            global_form_id,
            object_chain,
            frame_action_chain: Some(pending.frame_action_chain.clone()),
            scn_name: pending.scn_name.clone(),
            cmd_name: pending.cmd_name.clone(),
            args: pending.args.clone(),
            count: pending.end_time,
            end_time: pending.end_time,
        }
    }

    fn run_pending_frame_action_finish(&mut self, pending: PendingFrameActionFinish) -> Result<()> {
        if pending.cmd_name.is_empty() {
            return Ok(());
        }
        let item = self.frame_action_work_from_pending_finish(&pending);
        let final_count = if pending.end_time == -1 {
            0
        } else {
            pending.end_time
        };

        // START/START_REAL/END have already modified the live slot by the time the
        // deferred callback is drained. Temporarily restore the complete old state
        // and put it into C_elm_frame_action::finish()'s callback-visible shape.
        // After the callback, restore the outer state: this reproduces the C++
        // reinit(true) ordering without letting the old finish overwrite a new START.
        let outer_state = self.with_frame_action_mut(&item, |fa| {
            let outer_state = fa.clone();
            let mut finishing = pending.snapshot.clone();
            finishing.scn_name.clear();
            finishing.cmd_name.clear();
            finishing.counter.set_count(final_count);
            finishing.end_flag = true;
            *fa = finishing;
            outer_state
        });

        let call_args = Self::make_frame_action_call_args(
            item.frame_action_chain.as_ref(),
            item.object_chain.as_ref(),
            &pending.args,
        );
        let (prev_target, prev_chain) = self.set_frame_action_current_object(&item);
        let result = self.run_scene_user_cmd_inline(
            Some(&pending.scn_name),
            &pending.cmd_name,
            &call_args,
            self.cfg.fm_void,
            true,
        );
        self.restore_frame_action_current_object(prev_target, prev_chain);

        if pending.reinit_after_finish {
            let _ = self.with_frame_action_mut(&item, |fa| {
                fa.reinit_without_finish();
            });
        } else if let Some(outer_state) = outer_state {
            let _ = self.with_frame_action_mut(&item, |fa| {
                *fa = outer_state;
            });
        }
        if let Err(e) = result {
            self.ctx.unknown.record_note(&format!(
                "frame_action.finish.failed:{}:{}:{e}",
                pending.scn_name, pending.cmd_name
            ));
        }
        Ok(())
    }

    fn run_pending_button_action(&mut self, action: PendingButtonAction) -> Result<()> {
        // Original tona3/Siglus copies runtime input into script input before
        // frame_main_proc(), while object button actions are decided later from
        // the element/frame pass.  A scene or user command entered by a button
        // action must therefore not observe the same mouse down/up stock that
        // decided the button.  Clear edge stocks here while preserving held
        // state and mouse position.
        self.ctx.input.use_current();
        self.script_input_synced_this_frame = false;

        match action.kind {
            PendingButtonActionKind::UserCall {
                scn_name,
                cmd_name,
                z_no,
            } => {
                if scn_name.is_empty() {
                    return Ok(());
                }
                if crate::perf_flags::is_set("SG_DEBUG") {
                    eprintln!(
                        "[SG_DEBUG][BUTTON] run action scene={} cmd={} z_no={}",
                        scn_name, cmd_name, z_no
                    );
                }
                let entered = if !cmd_name.is_empty() {
                    self.enter_scene_user_cmd_call(Some(&scn_name), &cmd_name, &[])?
                } else if z_no >= 0 {
                    self.farcall_scene_name_ex(
                        &scn_name,
                        z_no as i32,
                        self.cfg.fm_void,
                        true,
                        &[],
                    )?;
                    true
                } else {
                    false
                };
                if entered {
                    self.ctx.excall_state.script_proc_requested = false;
                    self.suspended_scene_request = Some("BUTTON_SCENE");
                }
            }
            PendingButtonActionKind::Syscom {
                sys_type,
                sys_type_opt,
                mode,
            } => {
                self.run_pending_button_syscom_action(sys_type, sys_type_opt, mode)?;
            }
        }
        Ok(())
    }

    fn syscom_proc_trace_enabled() -> bool {
        crate::perf_flags::is_set("SG_SYSCOM_PROC_TRACE") || crate::perf_flags::is_set("SG_DEBUG")
    }

    fn syscom_trace_state(&self) -> String {
        let st = &self.ctx.globals.syscom;
        let msgbk_form = self.ctx.ids.form_global_msgbk;
        let msgbk_count = self
            .ctx
            .globals
            .msgbk_forms
            .get(&msgbk_form)
            .map(|m| m.history.len())
            .unwrap_or(0);
        let msgbk_visible_count = self
            .ctx
            .globals
            .msgbk_forms
            .get(&msgbk_form)
            .map(|m| {
                m.history
                    .iter()
                    .filter(|entry| {
                        entry.pct_flag
                            || !entry.msg_str.is_empty()
                            || !entry.disp_name.is_empty()
                            || !entry.original_name.is_empty()
                            || !entry.koe_no_list.is_empty()
                    })
                    .count()
            })
            .unwrap_or(0);
        format!(
            "read_skip={} auto_mode={} hide_mwnd={} msg_back_open={} msg_back_enable={} pending_proc={:?} msgbk_form={} msgbk_count={} msgbk_visible_count={} mwnd_waiting={} mwnd_visible_chars={} mwnd_wait_len={} msg_chars={}",
            st.read_skip.onoff,
            st.auto_mode.onoff,
            st.hide_mwnd.onoff,
            st.msg_back_open,
            st.msg_back.check_enabled(),
            st.pending_proc,
            msgbk_form,
            msgbk_count,
            msgbk_visible_count,
            self.ctx.ui.message_waiting(),
            self.ctx.ui.message_visible_chars(),
            self.ctx.ui.message_wait_message_len(),
            self.ctx.ui.message_text().unwrap_or("").chars().count()
        )
    }

    fn syscom_button_op(sys_type: i64) -> Option<(i32, &'static str)> {
        use crate::runtime::forms::codes::syscom_op;
        Some(match sys_type {
            1 => (syscom_op::CALL_SAVE_MENU, "CALL_SAVE_MENU"),
            2 => (syscom_op::CALL_LOAD_MENU, "CALL_LOAD_MENU"),
            3 => (
                syscom_op::SET_READ_SKIP_ONOFF_FLAG,
                "SET_READ_SKIP_ONOFF_FLAG",
            ),
            4 => (
                syscom_op::SET_AUTO_MODE_ONOFF_FLAG,
                "SET_AUTO_MODE_ONOFF_FLAG",
            ),
            5 => (syscom_op::RETURN_TO_SEL, "RETURN_TO_SEL"),
            6 => (
                syscom_op::SET_HIDE_MWND_ONOFF_FLAG,
                "SET_HIDE_MWND_ONOFF_FLAG",
            ),
            7 => (syscom_op::OPEN_MSG_BACK, "OPEN_MSG_BACK"),
            8 => (syscom_op::REPLAY_KOE, "REPLAY_KOE"),
            9 => (syscom_op::QUICK_SAVE, "QUICK_SAVE"),
            10 => (syscom_op::QUICK_LOAD, "QUICK_LOAD"),
            11 => (syscom_op::CALL_CONFIG_MENU, "CALL_CONFIG_MENU"),
            12 => (
                syscom_op::SET_LOCAL_EXTRA_SWITCH_ONOFF_FLAG,
                "SET_LOCAL_EXTRA_SWITCH_ONOFF_FLAG",
            ),
            13 => (
                syscom_op::SET_LOCAL_EXTRA_MODE_VALUE,
                "SET_LOCAL_EXTRA_MODE_VALUE",
            ),
            14 => (
                syscom_op::SET_GLOBAL_EXTRA_SWITCH_ONOFF,
                "SET_GLOBAL_EXTRA_SWITCH_ONOFF",
            ),
            15 => (
                syscom_op::SET_GLOBAL_EXTRA_MODE_VALUE,
                "SET_GLOBAL_EXTRA_MODE_VALUE",
            ),
            _ => return None,
        })
    }

    fn dispatch_syscom_button_op(&mut self, op: i32, params: &[Value]) -> Result<bool> {
        // In this VM, form dispatch is rooted at the GLOBAL.SYSCOM element id
        // (normally 63), not at the FM_SYSCOM type id (1600).  A normal script
        // call reaches syscom.rs as the element chain [GLOBAL_SYSCOM, op].
        // Button actions must use the same root or global::dispatch_form()
        // never reaches syscom::dispatch(), and the trace shows handled=false.
        let form_id = if self.ctx.ids.form_global_syscom != 0 {
            self.ctx.ids.form_global_syscom as i32
        } else {
            constants::global_form::SYSCOM as i32
        };

        let saved_call = self.ctx.vm_call.take();
        let saved_stack_len = self.ctx.stack.len();
        self.ctx.vm_call = Some(runtime::VmCallMeta {
            element: vec![form_id, op],
            al_id: 0,
            ret_form: self.cfg.fm_void as i64,
        });

        let result = runtime::dispatch_form_code(&mut self.ctx, form_id as u32, params);

        self.ctx.vm_call = saved_call;
        self.ctx.stack.truncate(saved_stack_len);
        result
    }

    fn run_pending_button_syscom_action(
        &mut self,
        sys_type: i64,
        sys_type_opt: i64,
        mode: i64,
    ) -> Result<()> {
        let trace = Self::syscom_proc_trace_enabled();
        let Some((op, op_name)) = Self::syscom_button_op(sys_type) else {
            if trace {
                eprintln!(
                    "[SYSCOM_PROC_TRACE] button sys_type={} sys_opt={} mode={} resolved=UNKNOWN before {}",
                    sys_type,
                    sys_type_opt,
                    mode,
                    self.syscom_trace_state()
                );
            }
            return Ok(());
        };

        if matches!(sys_type, 1 | 9) {
            crate::runtime::forms::syscom::prepare_runtime_save_thumb_capture(&mut self.ctx);
        }

        // This follows C_elm_object::check_button_action() in the original engine:
        // system buttons call the SYSCOM operation directly.  The form dispatcher
        // expects CommandContext::vm_call to carry the current element chain, so
        // constructing Value::Element in the argument list is not enough here.
        // Button actions also ignore command return values, so any values pushed
        // by the generic SYSCOM command handler are discarded after dispatch.
        let params: Vec<Value> = match sys_type {
            1 | 2 => Vec::new(),
            3 | 4 => vec![Value::Int(if mode == 0 { 1 } else { 0 })],
            6 => vec![Value::Int(1)],
            5 => vec![Value::Int(1), Value::Int(1), Value::Int(1)],
            7 | 8 | 11 => Vec::new(),
            9 => vec![Value::Int(sys_type_opt), Value::Int(1), Value::Int(1)],
            10 => vec![
                Value::Int(sys_type_opt),
                Value::Int(1),
                Value::Int(1),
                Value::Int(1),
            ],
            12 => vec![
                Value::Int(sys_type_opt),
                Value::Int(if mode == 0 { 1 } else { 0 }),
            ],
            14 => {
                let Some(&on) = self
                    .ctx
                    .globals
                    .syscom
                    .original_config
                    .global_extra_switch_flag
                    .get(sys_type_opt as usize)
                else {
                    return Ok(());
                };
                vec![Value::Int(sys_type_opt), Value::Int(i64::from(!on))]
            }
            13 | 15 => {
                let index = sys_type_opt as usize;
                let st = &self.ctx.globals.syscom;
                // C_elm_object::check_button_action increments the current slot,
                // wrapping at its own Gameexe item count.
                let (current, prefix, default_count) = if sys_type == 13 {
                    let Some(slot) = st.local_extra_modes.get(index) else {
                        return Ok(());
                    };
                    (slot.value, "SYSCOMMENU.LOCAL_EXTRA_MODE", 3)
                } else {
                    let Some(&value) = st.original_config.global_extra_mode_flag.get(index) else {
                        return Ok(());
                    };
                    (
                        value,
                        "CONFIG.GLOBAL_EXTRA_MODE",
                        if index < 2 { 3 } else { 1 },
                    )
                };
                let count = self
                    .ctx
                    .tables
                    .gameexe
                    .as_ref()
                    .and_then(|cfg| cfg.get_indexed_field_unquoted(prefix, index, "ITEM_CNT"))
                    .and_then(|s| s.parse::<i64>().ok())
                    .filter(|&n| n > 0)
                    .unwrap_or(default_count);
                vec![
                    Value::Int(sys_type_opt),
                    Value::Int(current.wrapping_add(1) % count),
                ]
            }
            _ => Vec::new(),
        };
        if trace {
            eprintln!(
                "[SYSCOM_PROC_TRACE] button sys_type={} sys_opt={} mode={} resolved={}({}) params={:?} before {}",
                sys_type,
                sys_type_opt,
                mode,
                op_name,
                op,
                params,
                self.syscom_trace_state()
            );
        }
        let dispatch_result = self.dispatch_syscom_button_op(op, &params);
        if trace {
            let status = match dispatch_result.as_ref() {
                Ok(handled) => format!("ok handled={}", handled),
                Err(err) => format!("err={}", err),
            };
            eprintln!(
                "[SYSCOM_PROC_TRACE] after resolved={}({}) status={} {}",
                op_name,
                op,
                status,
                self.syscom_trace_state()
            );
        }
        dispatch_result?;
        Ok(())
    }

    fn drain_pending_button_actions(&mut self) -> Result<()> {
        let mut budget = 64usize;
        while !self.ctx.globals.pending_button_actions.is_empty() {
            if budget == 0 {
                bail!("button action queue did not drain");
            }
            budget -= 1;
            let pending = std::mem::take(&mut self.ctx.globals.pending_button_actions);
            for action in pending {
                self.run_pending_button_action(action)?;
            }
        }
        Ok(())
    }

    pub fn process_pending_button_actions(&mut self) -> Result<()> {
        self.drain_pending_button_actions()
    }

    fn drain_pending_frame_action_finishes(&mut self) -> Result<()> {
        let mut budget = 64usize;
        while !self.ctx.globals.pending_frame_action_finishes.is_empty() {
            if budget == 0 {
                bail!("frame action finish queue did not drain");
            }
            budget -= 1;
            let pending = std::mem::take(&mut self.ctx.globals.pending_frame_action_finishes);
            for item in pending {
                self.run_pending_frame_action_finish(item)?;
            }
        }
        // C_elm_excall::free() performs finish callbacks synchronously and only
        // then releases F/counters/frame-action channels/stages. Runtime form
        // dispatch cannot recurse into the VM directly, so EXCALL.FREE defers
        // this final release until the finish queue has reached the same point.
        crate::runtime::forms::excall::finalize_pending_free(&mut self.ctx);
        Ok(())
    }

    pub fn tick_frame(&mut self) -> Result<()> {
        fa_prof::begin();
        let trace = crate::perf_flags::is_set("SG_TICK_TRACE")
            || crate::perf_flags::is_set("SG_FRAME_ACTION_TRACE");
        if trace {
            eprintln!(
                "[SG_TICK_TRACE] tick_frame start blocked={} halted={} scene={:?}",
                self.is_blocked(),
                self.halted,
                self.current_scene_name()
            );
        }
        self.drain_pending_button_actions()?;
        if self.ctx.globals.syscom.pending_proc.is_some() {
            if trace || crate::perf_flags::is_set("SG_DEBUG") {
                eprintln!(
                    "[SG_DEBUG][SYSCOM_PROC] stop frame tick before frame actions pending_proc={:?}",
                    self.ctx.globals.syscom.pending_proc
                );
            }
            return Ok(());
        }
        if self.ctx.globals.script.frame_action_time_stop_flag && trace {
            eprintln!(
                "[SG_TICK_TRACE] frame_action_time_stop_flag set; executing callbacks with frozen frame-action time"
            );
        }

        // C++ C_tnm_eng::frame() advances element time before frame_action_proc().
        // FRAME_ACTION callbacks read the already advanced counter value, then
        // C_elm_frame_action::frame() performs the end check later in the same
        // frame.  Keep the same order here; otherwise callbacks such as the MWND
        // rotating circle animation repeatedly observe the previous count.
        self.ctx.tick_frame();

        let mut work: Vec<FrameActionWork> = Vec::new();
        let mut global_form_ids: Vec<u32> =
            self.ctx.globals.frame_actions.keys().copied().collect();
        global_form_ids.sort_unstable();
        for form_id in global_form_ids {
            let Some(fa) = self.ctx.globals.frame_actions.get(&form_id) else {
                continue;
            };
            if !fa.cmd_name.is_empty() {
                work.push(FrameActionWork {
                    stage_idx: -1,
                    obj_idx: usize::MAX,
                    ch_idx: None,
                    global_form_id: Some(form_id),
                    object_chain: None,
                    frame_action_chain: Some(vec![form_id as i32]),
                    scn_name: fa.scn_name.clone(),
                    cmd_name: fa.cmd_name.clone(),
                    args: fa.args.clone(),
                    count: fa.counter.get_count(),
                    end_time: fa.end_time,
                });
            }
        }
        let mut global_list_form_ids: Vec<u32> = self
            .ctx
            .globals
            .frame_action_lists
            .keys()
            .copied()
            .collect();
        global_list_form_ids.sort_unstable();
        for form_id in global_list_form_ids {
            let Some(list) = self.ctx.globals.frame_action_lists.get(&form_id) else {
                continue;
            };
            for (idx, fa) in list.iter().enumerate() {
                if !fa.cmd_name.is_empty() {
                    work.push(FrameActionWork {
                        stage_idx: -1,
                        obj_idx: usize::MAX,
                        ch_idx: Some(idx),
                        global_form_id: Some(form_id),
                        object_chain: None,
                        frame_action_chain: Some(vec![
                            form_id as i32,
                            crate::runtime::forms::codes::ELM_ARRAY,
                            idx as i32,
                        ]),
                        scn_name: fa.scn_name.clone(),
                        cmd_name: fa.cmd_name.clone(),
                        args: fa.args.clone(),
                        count: fa.counter.get_count(),
                        end_time: fa.end_time,
                    });
                }
            }
        }
        let mut stage_form_ids: Vec<u32> = self.ctx.globals.stage_forms.keys().copied().collect();
        stage_form_ids.sort_unstable();
        for form_id in stage_form_ids {
            let Some(st) = self.ctx.globals.stage_forms.get(&form_id) else {
                continue;
            };
            let mut stage_ids: Vec<i64> = st.object_lists.keys().copied().collect();
            stage_ids.sort_unstable();
            for stage_idx in stage_ids {
                let Some(objs) = st.object_lists.get(&stage_idx) else {
                    continue;
                };
                for (obj_idx, obj) in objs.iter().enumerate() {
                    if st.is_embedded_object_slot(stage_idx, obj_idx)
                        || !st.object_slot_is_used(stage_idx, obj_idx)
                    {
                        continue;
                    }
                    let object_chain = vec![
                        form_id as i32,
                        self.ctx.ids.elm_array,
                        stage_idx as i32,
                        self.ctx.ids.stage_elm_object,
                        self.ctx.ids.elm_array,
                        obj_idx as i32,
                    ];
                    Self::collect_object_frame_action_work_recursive(
                        obj,
                        stage_idx,
                        obj_idx,
                        object_chain,
                        &mut work,
                    );
                }
            }

            let mut mwnd_stage_ids: Vec<i64> = st.mwnd_lists.keys().copied().collect();
            mwnd_stage_ids.sort_unstable();
            for stage_idx in mwnd_stage_ids {
                let Some(mwnds) = st.mwnd_lists.get(&stage_idx) else {
                    continue;
                };
                for (mwnd_idx, mwnd) in mwnds.iter().enumerate() {
                    for (obj_idx, obj) in mwnd.button_list.iter().enumerate() {
                        let object_chain = vec![
                            form_id as i32,
                            self.ctx.ids.elm_array,
                            stage_idx as i32,
                            crate::runtime::forms::codes::elm_value::STAGE_MWND,
                            self.ctx.ids.elm_array,
                            mwnd_idx as i32,
                            crate::runtime::forms::codes::elm_value::MWND_BUTTON,
                            self.ctx.ids.elm_array,
                            obj_idx as i32,
                        ];
                        Self::collect_object_frame_action_work_recursive(
                            obj,
                            stage_idx,
                            obj_idx,
                            object_chain,
                            &mut work,
                        );
                    }
                    for (obj_idx, obj) in mwnd.face_list.iter().enumerate() {
                        let object_chain = vec![
                            form_id as i32,
                            self.ctx.ids.elm_array,
                            stage_idx as i32,
                            crate::runtime::forms::codes::elm_value::STAGE_MWND,
                            self.ctx.ids.elm_array,
                            mwnd_idx as i32,
                            crate::runtime::forms::codes::elm_value::MWND_FACE,
                            self.ctx.ids.elm_array,
                            obj_idx as i32,
                        ];
                        Self::collect_object_frame_action_work_recursive(
                            obj,
                            stage_idx,
                            obj_idx,
                            object_chain,
                            &mut work,
                        );
                    }
                    for (obj_idx, obj) in mwnd.object_list.iter().enumerate() {
                        let object_chain = vec![
                            form_id as i32,
                            self.ctx.ids.elm_array,
                            stage_idx as i32,
                            crate::runtime::forms::codes::elm_value::STAGE_MWND,
                            self.ctx.ids.elm_array,
                            mwnd_idx as i32,
                            crate::runtime::forms::codes::elm_value::MWND_OBJECT,
                            self.ctx.ids.elm_array,
                            obj_idx as i32,
                        ];
                        Self::collect_object_frame_action_work_recursive(
                            obj,
                            stage_idx,
                            obj_idx,
                            object_chain,
                            &mut work,
                        );
                    }
                }
            }
        }
        if trace {
            eprintln!("[SG_TICK_TRACE] frame_action work items={}", work.len());
        }
        // C++ drives FRAME_ACTION from the engine proc loop independently of the
        // current script call depth. Do not stall object callbacks while a user
        // command/excall is active; MWND child setup relies on these callbacks.
        for item in work {
            if trace {
                eprintln!(
                    "[SG_TICK_TRACE] invoke stage={} obj={} ch={:?} global={:?} cmd={} count={} end_time={} args={:?}",
                    item.stage_idx,
                    item.obj_idx,
                    item.ch_idx,
                    item.global_form_id,
                    item.cmd_name,
                    item.count,
                    item.end_time,
                    item.args
                );
            }
            // Original order is C_tnm_eng::frame_action_proc() do_action() first,
            // then C_elm_frame_action::frame() checks for finish later in the frame.
            // This matters for end_time == 0 and for callbacks that replace their own
            // frame action.
            let call_args = Self::make_frame_action_call_args(
                item.frame_action_chain.as_ref(),
                item.object_chain.as_ref(),
                &item.args,
            );
            let (prev_target, prev_chain) = self.set_frame_action_current_object(&item);
            let fa_started = fa_prof::enabled().then(std::time::Instant::now);
            if let Err(e) = self.run_scene_user_cmd_inline(
                Some(&item.scn_name),
                &item.cmd_name,
                &call_args,
                self.cfg.fm_void,
                true,
            ) {
                self.ctx.unknown.record_note(&format!(
                    "frame_action.call.failed:{}:{}:{e}",
                    item.scn_name, item.cmd_name
                ));
            }
            self.restore_frame_action_current_object(prev_target, prev_chain);
            if let Some(started) = fa_started {
                fa_prof::add(&item.cmd_name, started.elapsed().as_secs_f64());
            }

            if let Some((finish_cmd_name, finish_args)) = self.begin_frame_action_finish(&item) {
                if trace {
                    eprintln!(
                        "[SG_TICK_TRACE] finish stage={} obj={} ch={:?} global={:?} cmd={} args={:?}",
                        item.stage_idx,
                        item.obj_idx,
                        item.ch_idx,
                        item.global_form_id,
                        finish_cmd_name,
                        finish_args
                    );
                }
                let finish_call_args = Self::make_frame_action_call_args(
                    item.frame_action_chain.as_ref(),
                    item.object_chain.as_ref(),
                    &finish_args,
                );
                let (prev_target, prev_chain) = self.set_frame_action_current_object(&item);
                if let Err(e) = self.run_scene_user_cmd_inline(
                    Some(&item.scn_name),
                    &finish_cmd_name,
                    &finish_call_args,
                    self.cfg.fm_void,
                    true,
                ) {
                    self.ctx.unknown.record_note(&format!(
                        "frame_action.finish_call.failed:{}:{}:{e}",
                        item.scn_name, finish_cmd_name
                    ));
                }
                self.restore_frame_action_current_object(prev_target, prev_chain);
                self.end_frame_action_finish(&item);
            }
        }
        if trace {
            eprintln!(
                "[SG_TICK_TRACE] after frame-action callbacks blocked={} halted={}",
                self.is_blocked(),
                self.halted
            );
        }
        self.script_input_synced_this_frame = false;
        let __scene = self.current_scene_name.clone().unwrap_or_default();
        if std::env::var_os("SG_BG_TRACE").is_some() && crate::perf_flags::is_set("SG_TICKP") {
            if let Some(st0) = self.ctx.globals.stage_forms.get(&0) {
                if let Some(list) = st0.object_lists.get(&0) {
                    if let Some(bg) = list.get(0) {
                        let x = bg.runtime.prop_events.x.get_total_value();
                        let fa_n = bg.frame_action_ch.len();
                        let fa0 = (&bg.frame_action.cmd_name, bg.frame_action.end_time);
                        static LASTX: std::sync::OnceLock<std::sync::Mutex<i32>> =
                            std::sync::OnceLock::new();
                        let mx = LASTX.get_or_init(|| std::sync::Mutex::new(i32::MIN));
                        let mut mxv = mx.lock().unwrap();
                        if x != *mxv {
                            eprintln!(
                                "[BG_TRACE] scene={:?} bg.x={} (delta {}) disp={} backend={:?} file={:?} fa_ch={} fa0={:?}",
                                __scene,
                                x,
                                x - *mxv,
                                bg.used,
                                bg.backend,
                                bg.file_name,
                                fa_n,
                                fa0
                            );
                            *mxv = x;
                        }
                    }
                }
            }
        }
        let __scene = self.current_scene_name.clone().unwrap_or_default();
        if crate::perf_flags::is_set("SG_WAIT_TRACE") && self.is_blocked() {
            let w = &self.ctx.wait;
            eprintln!(
                "[WAIT_BLK] scene={:?} line={} pc=0x{:x} wipe={} msg_reveal={} key={} until={:?} until_frame={} audio={} event={} movie={} quake={} modal={} pending_value={}",
                __scene,
                self.current_line_no,
                self.stream.get_prg_cntr(),
                w.wipe,
                w.message_reveal,
                w.waiting_for_key,
                w.until.map(|t| t.elapsed().as_millis() as i64),
                w.until_frame.is_some(),
                w.audio.is_some(),
                w.event.is_some(),
                w.movie.is_some(),
                w.quake.is_some(),
                w.system_modal,
                w.pending_value.is_some()
            );
        }
        fa_prof::end_tick(&__scene);
        Ok(())
    }

    pub fn restart_scene_name(&mut self, scene_name: &str, z_no: i32) -> Result<()> {
        let (stream, scene_no) = self.load_scene_stream(scene_name, z_no)?;
        self.ctx.reset_for_scene_restart();
        self.stream = stream;
        self.int_stack.clear();
        self.str_stack.clear();
        self.element_points.clear();
        self.call_stack.clear();
        self.call_stack.push(self.scene_base_call());
        self.gosub_return_stack.clear();
        self.user_props.clear();
        self.scene_user_props.clear();
        self.scene_stack.clear();
        self.ctx.local_save_snapshot = None;
        self.current_scene_no = Some(scene_no);
        self.current_scene_name = Some(scene_name.to_string());
        self.current_line_no = -1;
        self.ctx.current_scene_no = Some(scene_no as i64);
        self.ctx.current_scene_name = Some(scene_name.to_string());
        self.ctx.current_line_no = -1;
        self.halted = false;
        self.delayed_ret_form = None;
        Ok(())
    }

    pub fn has_sel_point(&self) -> bool {
        self.ctx.last_selection_save().is_some()
    }

    pub fn step(&mut self) -> Result<bool> {
        match self.step_inner(true) {
            Ok(running) => Ok(running),
            Err(err) => {
                // A decoded instruction may already have consumed operands before
                // reporting an error.  Continuing from that partial PC would make
                // the following frame interpret an operand byte as a fresh opcode.
                // The original engine treats such script errors as fatal, so stop
                // the VM at the first real failure instead of cascading into
                // CD_NONE / invalid element-point errors.
                self.halted = true;
                Err(err)
            }
        }
    }

    /// Reset the infinite-loop guard for one C++-style frame_main_proc pass.
    /// This is not a scheduling quota; it only preserves SIGLUS_VM_MAX_STEPS
    /// as a hard error if a script never reaches a proc/wait boundary.
    pub fn begin_script_proc_pump(&mut self) {
        self.steps = 0;
    }

    /// Execute one standalone SCRIPT proc pass. Direct callers get a fresh
    /// infinite-loop guard, while the winit shell uses run_script_proc_continue()
    /// inside its C++-style frame_main_proc loop.
    pub fn run_script_proc(&mut self) -> Result<bool> {
        self.begin_script_proc_pump();
        self.run_script_proc_continue()
    }

    /// Execute the current SCRIPT proc the same way the original engine's
    /// `tnm_proc_script()` does: keep stepping while the current proc is SCRIPT,
    /// and return only when a command changes the proc, enters a wait, returns,
    /// or stops the VM. There is no per-frame instruction quota here.
    pub fn run_script_proc_continue(&mut self) -> Result<bool> {
        if self.halted {
            return Ok(false);
        }
        if self.is_blocked() {
            return Ok(true);
        }

        if !self.script_input_synced_this_frame {
            self.ctx.sync_script_input_from_runtime();
            self.ctx.input.next_frame();
            self.script_input_synced_this_frame = true;
        }

        loop {
            let proc_generation_before = self.ctx.proc_generation();
            let running = match self.step_inner(true) {
                Ok(running) => running,
                Err(err) => {
                    // Do not retry a half-consumed instruction on the next redraw.
                    // Retrying from its operand field is what produced the later
                    // CD_NONE and invalid-element-point cascade.
                    self.halted = true;
                    return Err(err);
                }
            };
            if !running || self.halted {
                return Ok(running);
            }

            if self.is_blocked() {
                return Ok(true);
            }
            if self.ctx.proc_generation() != proc_generation_before {
                return Ok(true);
            }
        }
    }

    #[allow(dead_code)]
    fn step_inner(&mut self, respect_wait: bool) -> Result<bool> {
        self.yield_safe_after_step = false;
        if self.halted {
            return Ok(false);
        }

        // Normal scene execution is blocked by WAIT / WAIT_KEY.
        // Frame-action inline callbacks bypass this outer wait guard so the
        // frame phase can run object callbacks while the main script is waiting.
        if respect_wait {
            let blocked = self.ctx.wait_poll();
            if blocked {
                return Ok(true);
            }
        }

        // If the main script yielded a delayed return, materialize it only when
        // the normal script pump resumes. Frame-action callbacks intentionally
        // bypass the outer wait guard, so letting them take this value would
        // resume the blocked statement before the C++ wait proc has produced
        // its return value.
        if respect_wait {
            let delayed = self
                .call_stack
                .last_mut()
                .and_then(|frame| frame.delayed_ret_form.take());
            if let Some(rf) = delayed {
                if self.ctx.stack.is_empty() {
                    self.push_default_for_ret(rf);
                } else {
                    self.take_ctx_return(rf)?;
                }
            }
        }

        if self.cfg.max_steps > 0 && self.steps >= self.cfg.max_steps {
            let scene = self.current_scene_name.as_deref().unwrap_or("<none>");
            let scene_no = self
                .current_scene_no
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string());
            bail!(
                "VM reached SIGLUS_VM_MAX_STEPS={} (possible infinite loop) scene={} scene_no={} line={} pc=0x{:x}",
                self.cfg.max_steps,
                scene,
                scene_no,
                self.current_line_no,
                self.stream.get_prg_cntr()
            );
        }
        self.steps += 1;

        let pc_before = self.stream.get_prg_cntr();
        let opcode = match self.stream.pop_u8() {
            Ok(v) => v,
            Err(_) => {
                if self.return_from_scene(Vec::new())? {
                    return Ok(true);
                }
                self.halted = true;
                return Ok(false);
            }
        };
        if op_prof::enabled() {
            op_prof::count_op(opcode);
        }

        self.vm_trace_opcode(pc_before, opcode, "before");

        match opcode {
            CD_NL => {
                let line_no = self.stream.pop_i32()?;
                self.current_line_no = line_no;
                self.ctx.current_line_no = line_no as i64;
                self.yield_safe_after_step = true;
                // Compact element continuation is statement-local, but some title/menu code
                // keeps a base object element alive across `NL` boundaries and continues to use
                // compact child/property syntax on the following line. So we only drop the
                // continuation context when there is no live element on the VM stack anymore.
                if self.element_points.is_empty() {
                    self.ctx.globals.current_object_chain = None;
                    self.ctx.globals.current_stage_object = None;
                }
            }

            CD_PUSH => {
                let form_code = self.stream.pop_i32()?;
                self.exec_push(form_code)?;
            }
            CD_POP => {
                let form_code = self.stream.pop_i32()?;
                self.exec_pop(form_code)?;
            }
            CD_COPY => {
                let form_code = self.stream.pop_i32()?;
                self.exec_copy(form_code)?;
            }

            CD_ELM_POINT => {
                self.element_points.push(self.int_stack.len());
                self.vm_trace(
                    None,
                    format_args!("ELM_POINT push start={} ", self.int_stack.len()),
                );
            }
            CD_COPY_ELM => {
                self.exec_copy_element()?;
            }

            CD_PROPERTY => {
                let mut elm = self.pop_element_scratch()?;
                if self.vm_trace_matches() {
                    self.vm_trace(None, format_args!("CD_PROPERTY elm={:?}", elm));
                }
                let r = self.exec_property_slice(&mut elm);
                ELM_SCRATCH.with(|s| *s.borrow_mut() = elm);
                r?;
            }
            CD_DEC_PROP => {
                let form_code = self.stream.pop_i32()?;
                let prop_id = self.stream.pop_i32()?;

                let size = if form_code == self.cfg.fm_intlist || form_code == self.cfg.fm_strlist {
                    self.pop_int()?.max(0) as usize
                } else {
                    0usize
                };
                let prop_element = vec![constants::elm::create(
                    constants::elm::OWNER_CALL_PROP,
                    0,
                    prop_id,
                )];
                let value = if form_code == self.cfg.fm_int {
                    CallPropValue::Int(0)
                } else if form_code == self.cfg.fm_str {
                    CallPropValue::Str(String::new())
                } else if form_code == self.cfg.fm_intlist {
                    CallPropValue::IntList(vec![0; size])
                } else if form_code == self.cfg.fm_strlist {
                    CallPropValue::StrList(vec![String::new(); size])
                } else {
                    CallPropValue::Element(prop_element.clone())
                };

                let frame = self
                    .call_stack
                    .last_mut()
                    .ok_or_else(|| anyhow!("call stack underflow"))?;
                frame.user_props.push(CallProp {
                    prop_id,
                    form: form_code,
                    decl_size: size,
                    element: prop_element,
                    value,
                });
            }
            CD_ARG => {
                // Expand stack arguments into the current call's declared properties
                // (tnm_expand_arg_into_call_flag).
                let (frame_action_proc, actual_arg_cnt, forms): (bool, usize, Vec<i32>) = {
                    let frame = self
                        .call_stack
                        .last()
                        .ok_or_else(|| anyhow!("call stack underflow"))?;
                    (
                        frame.frame_action_proc,
                        frame.arg_cnt,
                        frame.user_props.iter().map(|p| p.form).collect(),
                    )
                };

                if frame_action_proc {
                    if forms.first().copied() != Some(crate::runtime::forms::codes::FM_FRAMEACTION)
                    {
                        bail!("frame_action CD_ARG requires first argument to be FM_FRAMEACTION");
                    }
                    if actual_arg_cnt != forms.len() {
                        bail!(
                            "frame_action CD_ARG argument count mismatch: declared={} actual={}",
                            forms.len(),
                            actual_arg_cnt
                        );
                    }
                }

                // Pop values in reverse order to match the original stack layout.
                let mut values: Vec<CallPropValue> = Vec::with_capacity(forms.len());
                for &form in forms.iter().rev() {
                    let v = if form == self.cfg.fm_int {
                        CallPropValue::Int(self.pop_int()?)
                    } else if form == self.cfg.fm_str {
                        CallPropValue::Str(self.pop_str()?)
                    } else {
                        CallPropValue::Element(self.pop_element()?)
                    };
                    values.push(v);
                }
                values.reverse();

                {
                    let frame = self
                        .call_stack
                        .last_mut()
                        .ok_or_else(|| anyhow!("call stack underflow"))?;
                    for (prop, v) in frame.user_props.iter_mut().zip(values.into_iter()) {
                        match (&v, prop.form) {
                            (CallPropValue::Int(_), f) if f == self.cfg.fm_int => {
                                prop.value = v;
                            }
                            (CallPropValue::Str(_), f) if f == self.cfg.fm_str => {
                                prop.value = v;
                            }
                            (CallPropValue::Element(e), _) => {
                                // C++ tnm_expand_arg_into_call_flag() writes all non-int/str
                                // arguments into user_prop_list[i].element directly.
                                prop.element = e.clone();
                                if matches!(
                                    prop.form,
                                    crate::runtime::forms::codes::FM_INTREF
                                        | crate::runtime::forms::codes::FM_STRREF
                                        | crate::runtime::forms::codes::FM_INTLISTREF
                                        | crate::runtime::forms::codes::FM_STRLISTREF
                                        | crate::runtime::forms::codes::FM_LIST
                                ) {
                                    prop.value = CallPropValue::Element(e.clone());
                                }
                            }
                            _ => {
                                prop.value = v;
                            }
                        }
                    }
                }
                let frame_state = self.call_stack.last().map(|frame| {
                    format!(
                        "ret_form={} arg_cnt={} props={:?} L0_8={:?} K0_4={:?}",
                        frame.ret_form,
                        frame.arg_cnt,
                        frame.user_props,
                        &frame.int_args[..frame.int_args.len().min(8)],
                        &frame.str_args[..frame.str_args.len().min(4)]
                    )
                });
                if self.vm_trace_matches() {
                    self.vm_trace(
                        Some(pc_before),
                        format_args!("ARG expanded frame={:?}", frame_state),
                    );
                }
            }

            CD_GOTO => {
                let label_no = self.stream.pop_i32()?;
                self.sg_omv_trace(format!("GOTO label={} taken=true", label_no));
                self.stream.jump_to_label(label_no.max(0) as usize)?;
            }
            CD_GOTO_TRUE => {
                let label_no = self.stream.pop_i32()?;
                let before_tail_start = self.int_stack.len().saturating_sub(16);
                let before_tail = self.int_stack[before_tail_start..].to_vec();
                let cond = self.pop_int()?;
                let taken = cond != 0;
                self.sg_omv_trace(format!(
                    "GOTO_TRUE label={} cond={} taken={}",
                    label_no, cond, taken
                ));
                self.trace_cf_branch_goto(
                    pc_before,
                    "GOTO_TRUE",
                    label_no,
                    cond,
                    taken,
                    &before_tail,
                );
                if taken {
                    self.stream.jump_to_label(label_no.max(0) as usize)?;
                }
            }
            CD_GOTO_FALSE => {
                let label_no = self.stream.pop_i32()?;
                let before_tail_start = self.int_stack.len().saturating_sub(16);
                let before_tail = self.int_stack[before_tail_start..].to_vec();
                let cond = self.pop_int()?;
                let taken = cond == 0;
                self.sg_omv_trace(format!(
                    "GOTO_FALSE label={} cond={} taken={}",
                    label_no, cond, taken
                ));
                self.trace_cf_branch_goto(
                    pc_before,
                    "GOTO_FALSE",
                    label_no,
                    cond,
                    taken,
                    &before_tail,
                );
                if taken {
                    self.stream.jump_to_label(label_no.max(0) as usize)?;
                }
            }
            CD_GOSUB => {
                let label_no = self.stream.pop_i32()?;
                let _args = self.pop_arg_list()?;
                let return_pc = self.stream.get_prg_cntr();
                self.vm_trace(
                    Some(pc_before),
                    format_args!("GOSUB label={} return_pc=0x{return_pc:x}", label_no),
                );

                // Save return info on the caller frame .
                let caller = self
                    .call_stack
                    .last_mut()
                    .ok_or_else(|| anyhow!("call stack underflow"))?;
                caller.return_pc = return_pc;
                caller.ret_form = self.cfg.fm_int;
                self.gosub_return_stack.push((return_pc, self.cfg.fm_int));

                // Enter callee context.
                let scratch_args = self.call_scratch_from_args(&_args);
                let mut callee = self.make_call_frame(
                    self.cfg.fm_void,
                    false,
                    false,
                    _args.len(),
                    Some(scratch_args),
                );
                callee.return_override = Some((return_pc, self.cfg.fm_int));
                self.call_stack.push(callee);

                self.stream.jump_to_label(label_no.max(0) as usize)?;
            }
            CD_GOSUBSTR => {
                let label_no = self.stream.pop_i32()?;
                let _args = self.pop_arg_list()?;
                let return_pc = self.stream.get_prg_cntr();
                self.vm_trace(
                    Some(pc_before),
                    format_args!("GOSUBSTR label={} return_pc=0x{return_pc:x}", label_no),
                );

                let caller = self
                    .call_stack
                    .last_mut()
                    .ok_or_else(|| anyhow!("call stack underflow"))?;
                caller.return_pc = return_pc;
                caller.ret_form = self.cfg.fm_str;
                self.gosub_return_stack.push((return_pc, self.cfg.fm_str));

                let scratch_args = self.call_scratch_from_args(&_args);
                let mut callee = self.make_call_frame(
                    self.cfg.fm_void,
                    false,
                    false,
                    _args.len(),
                    Some(scratch_args),
                );
                callee.return_override = Some((return_pc, self.cfg.fm_str));
                self.call_stack.push(callee);

                self.stream.jump_to_label(label_no.max(0) as usize)?;
            }
            CD_RETURN => {
                let args = self.pop_arg_list()?;
                let frame_state = self.call_stack.last().map(|frame| {
                    format!(
                        "ret_form={} arg_cnt={} props={:?} L0_8={:?} K0_4={:?}",
                        frame.ret_form,
                        frame.arg_cnt,
                        frame.user_props,
                        &frame.int_args[..frame.int_args.len().min(8)],
                        &frame.str_args[..frame.str_args.len().min(4)]
                    )
                });
                self.vm_trace(
                    Some(pc_before),
                    format_args!(
                        "RETURN decoded argc={} args={:?} call_depth={} scene_stack={} frame={:?}",
                        args.len(),
                        args,
                        self.call_stack.len(),
                        self.scene_stack.len(),
                        frame_state
                    ),
                );
                self.sg_omv_trace(format!(
                    "RETURN argc={} args={:?} call_depth={} scene_stack={}",
                    args.len(),
                    args,
                    self.call_stack.len(),
                    self.scene_stack.len()
                ));
                if self.call_stack.len() == 1 {
                    if self.return_from_scene(args.clone())? {
                        return Ok(true);
                    }
                    self.halted = true;
                    return Ok(false);
                }
                if self.exec_return(args)? {
                    return Ok(false);
                }
            }

            CD_ASSIGN => {
                let left_form = self.stream.pop_i32()?;
                let right_form = self.stream.pop_i32()?;
                let al_id = self.stream.pop_i32()?;
                let rhs = self.pop_value_for_form(right_form)?;
                let elm = self.pop_element()?;
                self.vm_trace(
                    Some(pc_before),
                    format_args!(
                        "ASSIGN decoded left_form={} right_form={} al_id={} elm={:?} rhs={:?}",
                        left_form, right_form, al_id, elm, rhs
                    ),
                );
                self.exec_assign(elm, al_id, rhs)?;
                let frame_state = self.call_stack.last().map(|frame| {
                    format!(
                        "ret_form={} arg_cnt={} props={:?} L0_8={:?} K0_4={:?}",
                        frame.ret_form,
                        frame.arg_cnt,
                        frame.user_props,
                        &frame.int_args[..frame.int_args.len().min(8)],
                        &frame.str_args[..frame.str_args.len().min(4)]
                    )
                });
                self.vm_trace(
                    Some(pc_before),
                    format_args!("ASSIGN applied frame={:?}", frame_state),
                );
            }

            CD_OPERATE_1 => {
                let form_code = self.stream.pop_i32()?;
                let opr = self.stream.pop_u8()?;
                self.exec_operate_1(form_code, opr)?;
            }
            CD_OPERATE_2 => {
                let form_l = self.stream.pop_i32()?;
                let form_r = self.stream.pop_i32()?;
                let opr = self.stream.pop_u8()?;
                self.exec_operate_2(form_l, form_r, opr)?;
            }
            CD_COMMAND => {
                // CD_COMMAND reads: arg_list_id, arg_list, element, named_arg_cnt, named_arg_ids..., ret_form
                let arg_list_id = self.stream.pop_i32()?;
                let mut args = self.pop_arg_list()?;
                let elm = self.pop_element()?;

                let named_arg_cnt = self.stream.pop_i32()?;
                if named_arg_cnt < 0 {
                    bail!("negative named_arg_cnt={named_arg_cnt}");
                }

                let mut named_ids: Vec<i32> = Vec::with_capacity(named_arg_cnt as usize);
                for _ in 0..(named_arg_cnt as usize) {
                    named_ids.push(self.stream.pop_i32()?);
                }

                if !named_ids.is_empty() {
                    let n = named_ids.len().min(args.len());
                    for a in 0..n {
                        let idx = args.len() - 1 - a;
                        let id = named_ids[a];
                        let v = std::mem::replace(&mut args[idx], crate::runtime::Value::Int(0));
                        args[idx] = crate::runtime::Value::NamedArg {
                            id,
                            value: Box::new(v),
                        };
                    }
                }

                let ret_form = self.stream.pop_i32()?;
                if let Some(raw_head) = elm.first().copied() {
                    let form_id = self.canonical_runtime_form_id(raw_head as u32) as i32;
                    let op_id = if elm.len() >= 2 { elm[1] } else { arg_list_id };
                    self.sg_omv_trace_command(
                        "CD_COMMAND",
                        &elm,
                        form_id,
                        op_id,
                        arg_list_id,
                        ret_form,
                        &args,
                    );
                }
                let _ = self.ctx.take_read_flag_no_request();
                let block_generation = self.ctx.wait.block_generation();
                let proc_generation = self.ctx.proc_generation();
                self.exec_command(elm, arg_list_id, ret_form, &mut args)?;
                self.drain_runtime_save_load_requests()?;
                if self.ctx.take_read_flag_no_request() {
                    // SiglusCompiler's command read-flag ABI changed over
                    // time, and old scenes can mix both forms in one scene:
                    // KOE may continue directly with CD_POP while SELBTN later
                    // in the same bytecode already carries a trailing i32.
                    // SceneStream resolves the exact command boundaries by
                    // parsing the whole scene against the monotonically
                    // numbered read_flag_list. Never decide this from the local
                    // bytes alone: CD_POP/FM_VOID starts 03 00 00 00 00 and can
                    // collide with a real read_flag_no=3 on the same line.
                    if self.stream.has_resolved_command_read_flag_layout() {
                        if let Some(expected) = self.stream.command_read_flag_no_at_current_pc() {
                            let read_flag_no = self.stream.pop_i32()?;
                            if read_flag_no != expected {
                                bail!(
                                    "scene read-flag layout mismatch at pc=0x{:x}: expected {}, got {}",
                                    self.stream.get_prg_cntr().saturating_sub(4),
                                    expected,
                                    read_flag_no
                                );
                            }
                            self.ctx.submit_read_flag_no(read_flag_no);
                        } else {
                            self.ctx.discard_read_flag_no_request();
                        }
                    } else {
                        // Do not regress scenes whose historical layout cannot
                        // be proven by the static scan. Preserve the previous
                        // modern-engine behavior rather than guessing legacy.
                        let read_flag_no = self.stream.pop_i32()?;
                        self.ctx.submit_read_flag_no(read_flag_no);
                    }
                }
                if self.ctx.proc_generation() != proc_generation {
                    return Ok(true);
                }
                if respect_wait
                    && self.ctx.wait.block_generation() != block_generation
                    && self.ctx.wait_poll()
                {
                    return Ok(true);
                }
            }
            CD_TEXT => {
                let rf_flag_no = self.stream.pop_i32()?;
                let text = self.pop_str()?;
                // `tnm_msg_proc_start_msg_block()` takes the savepoint before
                // the first character is appended.  Split that transition out
                // so backlog entries point to the exact pre-message state.
                if !text.is_empty()
                    && crate::runtime::forms::stage::prepare_current_mwnd_msg_block(&mut self.ctx)
                {
                    self.drain_runtime_save_load_requests()?;
                }
                if !crate::runtime::forms::stage::cd_text_current_mwnd(
                    &mut self.ctx,
                    &text,
                    rf_flag_no as i64,
                ) {
                    self.ctx.ui.set_message(text);
                }
                // CD_TEXT is a dedicated VM opcode (not CD_COMMAND), so it
                // must drain the deferred message savepoint itself. When a
                // preceding CD_NAME started the block this captures the exact
                // pre-message continuation, matching C++ savepoint ordering.
                self.drain_runtime_save_load_requests()?;
            }
            CD_NAME => {
                let name = self.pop_str()?;
                // Names start a message block in the native engine too; take
                // the savepoint before the name is copied into the window.
                if crate::runtime::forms::stage::prepare_current_mwnd_msg_block(&mut self.ctx) {
                    self.drain_runtime_save_load_requests()?;
                }
                if !crate::runtime::forms::stage::cd_name_current_mwnd(&mut self.ctx, &name) {
                    self.ctx.ui.set_name(name);
                }
            }
            CD_SEL_BLOCK_START => {
                // Selection blocks are handled by higher-level UI commands.
                // Keep a marker to avoid breaking control flow.
            }
            CD_SEL_BLOCK_END => {
                // The original VM leaves a result on the int stack for certain selection constructs.
                // Default to 0 (first choice) if scripts expect a value.
                self.push_int(0);
            }

            CD_EOF => {
                if self.return_from_scene(Vec::new())? {
                    return Ok(true);
                }
                self.halted = true;
                return Ok(false);
            }

            CD_NONE => {
                // In the original engine this is treated as a fatal script error.
                // Stop execution and record it.
                *self.unknown_opcodes.entry(opcode).or_insert(0) += 1;
                let scn_cmd_context = self.vm_scn_cmd_context(pc_before);
                eprintln!(
                    "VM hit CD_NONE scene={} line={} pc=0x{:x} {} bytes={:02x?}; stopping",
                    self.current_scene_name.as_deref().unwrap_or("<none>"),
                    self.current_line_no,
                    pc_before,
                    scn_cmd_context,
                    &self.stream.scn
                        [pc_before.saturating_sub(8)..self.stream.scn.len().min(pc_before + 16)]
                );
                self.halted = true;
                return Ok(false);
            }

            other => {
                *self.unknown_opcodes.entry(other).or_insert(0) += 1;
                println!(
                    "VM unknown opcode=0x{other:02x} at pc=0x{:x}; stopping",
                    pc_before
                );
                self.halted = true;
                return Ok(false);
            }
        }

        Ok(true)
    }

    pub fn run(&mut self) -> Result<()> {
        while self.step()? {}
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Stack helpers
    // ---------------------------------------------------------------------

    fn push_int(&mut self, v: i32) {
        if !op_prof::enabled() {
            return self.push_int_inner_op(v);
        }
        let __t = std::time::Instant::now();
        let __r = self.push_int_inner_op(v);
        op_prof::mark(4, __t);
        __r
    }
    fn push_int_inner_op(&mut self, v: i32) {
        self.int_stack.push(v);
        if self.vm_trace_matches() {
            self.vm_trace(None, format_args!("push_int {}", v));
        }
    }

    fn pop_int(&mut self) -> Result<i32> {
        match self.int_stack.pop() {
            Some(v) => {
                if self.vm_trace_matches() {
                    self.vm_trace(None, format_args!("pop_int -> {}", v));
                }
                Ok(v)
            }
            None => {
                self.vm_trace(None, "pop_int underflow");
                Err(anyhow!(
                    "int stack underflow: scene={} scene_no={} line={} pc=0x{:x}",
                    self.current_scene_name.as_deref().unwrap_or("<none>"),
                    self.current_scene_no
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    self.current_line_no,
                    self.stream.get_prg_cntr()
                ))
            }
        }
    }

    fn peek_int(&self) -> Result<i32> {
        self.int_stack
            .last()
            .copied()
            .ok_or_else(|| anyhow!("int stack underflow"))
    }

    fn push_str(&mut self, s: String) {
        let preview = if s.chars().count() > 48 {
            let mut tmp = s.chars().take(48).collect::<String>();
            tmp.push('…');
            tmp
        } else {
            s.clone()
        };
        self.str_stack.push(s);
        if self.vm_trace_matches() {
            self.vm_trace(None, format_args!("push_str {:?}", preview));
        }
    }

    fn pop_str(&mut self) -> Result<String> {
        match self.str_stack.pop() {
            Some(v) => {
                let preview = if v.chars().count() > 48 {
                    let mut tmp = v.chars().take(48).collect::<String>();
                    tmp.push('…');
                    tmp
                } else {
                    v.clone()
                };
                if self.vm_trace_matches() {
                    self.vm_trace(None, format_args!("pop_str -> {:?}", preview));
                }
                Ok(v)
            }
            None => {
                self.vm_trace(None, "pop_str underflow");
                Err(anyhow!(
                    "str stack underflow: scene={} scene_no={} line={} pc=0x{:x}",
                    self.current_scene_name.as_deref().unwrap_or("<none>"),
                    self.current_scene_no
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    self.current_line_no,
                    self.stream.get_prg_cntr()
                ))
            }
        }
    }

    fn peek_str(&self) -> Result<String> {
        self.str_stack
            .last()
            .cloned()
            .ok_or_else(|| anyhow!("str stack underflow"))
    }

    fn push_element(&mut self, elm: Vec<i32>) {
        if !op_prof::enabled() {
            return self.push_element_inner_op(elm);
        }
        let __t = std::time::Instant::now();
        let __r = self.push_element_inner_op(elm);
        op_prof::mark(5, __t);
        __r
    }
    fn push_element_inner_op(&mut self, elm: Vec<i32>) {
        self.element_points.push(self.int_stack.len());
        self.int_stack.extend_from_slice(&elm);
        if self.vm_trace_matches() {
            self.vm_trace(None, format_args!("push_element {:?}", elm));
        }
    }

    fn pop_element(&mut self) -> Result<Vec<i32>> {
        let start = match self.element_points.pop() {
            Some(v) => v,
            None => {
                self.vm_trace(None, "pop_element underflow (missing ELM_POINT)");
                return Err(anyhow!("element stack underflow (missing ELM_POINT)"));
            }
        };
        if start > self.int_stack.len() {
            self.vm_trace(
                None,
                format_args!(
                    "pop_element invalid start={} len={}",
                    start,
                    self.int_stack.len()
                ),
            );
            bail!(
                "invalid element point start={start} len={}",
                self.int_stack.len()
            );
        }
        let elm = self.int_stack[start..].to_vec();
        self.int_stack.truncate(start);
        if self.vm_trace_matches() {
            self.vm_trace(None, format_args!("pop_element -> {:?}", elm));
        }
        Ok(elm)
    }

    /// Zero-alloc variant used by the hot CD_PROPERTY path: the element chain
    /// is moved into a thread-local scratch buffer (original engine reuses a
    /// fixed S_element storage here) and handed to exec_property by slice.
    fn pop_element_scratch(&mut self) -> Result<Vec<i32>> {
        let start = match self.element_points.pop() {
            Some(v) => v,
            None => {
                self.vm_trace(None, "pop_element underflow (missing ELM_POINT)");
                return Err(anyhow!("element stack underflow (missing ELM_POINT)"));
            }
        };
        if start > self.int_stack.len() {
            bail!(
                "invalid element point start={start} len={}",
                self.int_stack.len()
            );
        }
        let mut scratch = ELM_SCRATCH.with(|s| std::mem::take(&mut *s.borrow_mut()));
        scratch.clear();
        scratch.extend_from_slice(&self.int_stack[start..]);
        self.int_stack.truncate(start);
        Ok(scratch)
    }

    fn extract_array_index(&self, elm: &[i32]) -> Option<usize> {
        if elm.len() >= 3 && elm[1] == self.ctx.ids.elm_array {
            let idx = elm[2];
            if idx >= 0 {
                return Some(idx as usize);
            }
        }
        None
    }

    fn user_prop_decl(&self, prop_id: u16) -> Option<(i32, usize)> {
        let prop_idx = prop_id as usize;
        if let Some(pck) = self.scene_pck_cache.as_ref() {
            if prop_idx < pck.inc_props.len() {
                let decl = &pck.inc_props[prop_idx];
                return Some((decl.form, decl.size.max(0) as usize));
            }
        } else if prop_idx < self.stream.header.scn_prop_cnt.max(0) as usize {
            // Some VM/unit-test entry points construct a SceneVm directly from
            // one scene chunk and do not eagerly load Scene.pck metadata.  In
            // that mode the bytecode still numbers the shared/inc properties
            // from zero, and this scene chunk carries the matching declarations
            // in its own prop table.  Treat them as authoritative until the
            // pack cache is available; otherwise scalar input/menu variables
            // are mis-created as generic lists and title clicks never latch.
            let off =
                (self.stream.header.scn_prop_list_ofs.max(0) as usize).checked_add(prop_idx * 8)?;
            if off + 8 <= self.stream.chunk.len() {
                let form = i32::from_le_bytes(self.stream.chunk[off..off + 4].try_into().unwrap());
                let size =
                    i32::from_le_bytes(self.stream.chunk[off + 4..off + 8].try_into().unwrap());
                return Some((form, size.max(0) as usize));
            }
        }

        let local_idx = prop_idx.saturating_sub(
            self.scene_pck_cache
                .as_ref()
                .map(|pck| pck.inc_props.len())
                .unwrap_or(0),
        );
        let list_ofs = self.stream.header.scn_prop_list_ofs.max(0) as usize;
        let cnt = self.stream.header.scn_prop_cnt.max(0) as usize;
        if local_idx < cnt {
            let off = list_ofs.checked_add(local_idx * 8)?;
            if off + 8 <= self.stream.chunk.len() {
                let form = i32::from_le_bytes(self.stream.chunk[off..off + 4].try_into().unwrap());
                let size =
                    i32::from_le_bytes(self.stream.chunk[off + 4..off + 8].try_into().unwrap());
                return Some((form, size.max(0) as usize));
            }
        }
        None
    }

    fn default_user_prop_element(&self, prop_id: u16, _form: i32) -> Vec<i32> {
        let head = constants::elm::create(constants::elm::OWNER_USER_PROP, 0, prop_id as i32);
        vec![head]
    }

    fn default_user_prop_slot_element(&self, prop_id: u16, idx: usize) -> Vec<i32> {
        vec![
            constants::elm::create(constants::elm::OWNER_USER_PROP, 0, prop_id as i32),
            self.ctx.ids.elm_array,
            idx as i32,
        ]
    }

    fn default_user_prop_cell(&self, prop_id: u16) -> UserPropCell {
        let (form, size) = self
            .user_prop_decl(prop_id)
            .unwrap_or((self.cfg.fm_list, 0));
        self.default_user_prop_cell_with_decl(prop_id, form, size)
    }

    fn default_user_prop_cell_with_decl(
        &self,
        prop_id: u16,
        form: i32,
        size: usize,
    ) -> UserPropCell {
        let mut cell = UserPropCell::new(form, self.default_user_prop_element(prop_id, form));
        if form == self.cfg.fm_intlist {
            cell.int_list = vec![0; size];
        } else if form == self.cfg.fm_strlist {
            cell.str_list = vec![String::new(); size];
        } else if form == self.cfg.fm_list && size > 0 {
            let mut items = Vec::with_capacity(size);
            for i in 0..size {
                let mut slot = UserPropCell::new(
                    self.cfg.fm_list,
                    self.default_user_prop_slot_element(prop_id, i),
                );
                slot.form = self.cfg.fm_list;
                items.push(slot);
            }
            cell.list_items = items;
        }
        cell
    }

    fn user_prop_cell_from_value(
        &self,
        rhs: Value,
        declared_form: i32,
        element: Vec<i32>,
        prop_id: Option<u16>,
    ) -> UserPropCell {
        let mut cell = UserPropCell::new(declared_form, element.clone());
        match rhs {
            Value::NamedArg { value, .. } => {
                return self.user_prop_cell_from_value(*value, declared_form, element, prop_id);
            }
            Value::Int(n) => {
                cell.form = self.cfg.fm_int;
                cell.int_value = n as i32;
            }
            Value::Str(s) => {
                cell.form = self.cfg.fm_str;
                cell.str_value = s;
            }
            Value::Element(e) => {
                cell.form = declared_form;
                cell.element = e;
            }
            Value::List(items) => {
                if declared_form == self.cfg.fm_intlist {
                    cell.form = self.cfg.fm_intlist;
                    cell.int_list = items
                        .into_iter()
                        .map(|item| item.as_i64().unwrap_or(0) as i32)
                        .collect();
                } else if declared_form == self.cfg.fm_strlist {
                    cell.form = self.cfg.fm_strlist;
                    cell.str_list = items
                        .into_iter()
                        .map(|item| item.as_str().unwrap_or("").to_string())
                        .collect();
                } else {
                    cell.form = self.cfg.fm_list;
                    let mut out = Vec::with_capacity(items.len());
                    for (idx, item) in items.into_iter().enumerate() {
                        let slot_element = if let Some(pid) = prop_id {
                            self.default_user_prop_slot_element(pid, idx)
                        } else {
                            vec![]
                        };
                        out.push(self.user_prop_cell_from_value(
                            item,
                            self.cfg.fm_list,
                            slot_element,
                            prop_id,
                        ));
                    }
                    cell.list_items = out;
                }
            }
        }
        cell
    }

    fn consume_array_sub_signed<'b>(&self, sub: &'b [i32]) -> Option<(i32, &'b [i32])> {
        if sub.len() >= 2 && self.call_array_marker(sub[0]) {
            Some((sub[1], &sub[2..]))
        } else {
            None
        }
    }

    fn consume_array_sub<'b>(&self, sub: &'b [i32]) -> Option<(usize, &'b [i32])> {
        let (index, rest) = self.consume_array_sub_signed(sub)?;
        usize::try_from(index).ok().map(|index| (index, rest))
    }

    fn intlist_bit_get(values: &[i32], bit: i32, index: usize) -> i32 {
        let word = values
            .get(index / (32 / bit as usize))
            .copied()
            .unwrap_or(0) as u32;
        let shift = (index % (32 / bit as usize)) * bit as usize;
        let mask = ((1u32 << bit) - 1) << shift;
        ((word & mask) >> shift) as i32
    }

    fn intlist_dispatch_read(
        &mut self,
        values: &[i32],
        sub: &[i32],
        fallback_element: &[i32],
    ) -> Result<()> {
        use crate::runtime::forms::codes::{
            ELM_ARRAY, ELM_INTLIST_BIT, ELM_INTLIST_BIT2, ELM_INTLIST_BIT4, ELM_INTLIST_BIT8,
            ELM_INTLIST_BIT16, ELM_INTLIST_GET_SIZE,
        };
        let sub = if sub.len() == 1 && self.call_array_marker(sub[0]) {
            &[][..]
        } else {
            sub
        };
        if sub.is_empty() {
            self.push_element(fallback_element.to_vec());
            return Ok(());
        }
        if let Some((idx, rest)) = self.consume_array_sub_signed(sub) {
            if !rest.is_empty() {
                bail!("unsupported chained intlist array access {:?}", sub);
            }
            let value = usize::try_from(idx)
                .ok()
                .and_then(|idx| values.get(idx).copied())
                .unwrap_or(0);
            self.push_int(value);
            return Ok(());
        }
        match sub[0] {
            ELM_INTLIST_GET_SIZE => {
                self.push_int(values.len() as i32);
            }
            ELM_INTLIST_BIT | ELM_INTLIST_BIT2 | ELM_INTLIST_BIT4 | ELM_INTLIST_BIT8
            | ELM_INTLIST_BIT16 => {
                let bit = match sub[0] {
                    ELM_INTLIST_BIT => 1,
                    ELM_INTLIST_BIT2 => 2,
                    ELM_INTLIST_BIT4 => 4,
                    ELM_INTLIST_BIT8 => 8,
                    _ => 16,
                };
                if let Some((idx, rest)) = self.consume_array_sub_signed(&sub[1..]) {
                    if !rest.is_empty() {
                        bail!("unsupported chained intlist bit access {:?}", sub);
                    }
                    let value = usize::try_from(idx)
                        .ok()
                        .map(|idx| Self::intlist_bit_get(values, bit, idx))
                        .unwrap_or(0);
                    self.push_int(value);
                } else {
                    let mut chained = fallback_element.to_vec();
                    chained.extend_from_slice(sub);
                    self.push_element(chained);
                }
            }
            _ => self.push_element(fallback_element.to_vec()),
        }
        Ok(())
    }

    fn push_user_prop_cell_result(
        &mut self,
        cell: &UserPropCell,
        sub: &[i32],
        full_elm: &[i32],
    ) -> Result<()> {
        use crate::runtime::forms::codes::{
            ELM_STRLIST_GET_SIZE, FM_INTLISTREF, FM_INTREF, FM_STRLISTREF, FM_STRREF,
        };

        let sub = if sub.len() == 1 && self.call_array_marker(sub[0]) {
            &[][..]
        } else {
            sub
        };
        if cell.form == self.cfg.fm_int && sub.is_empty() {
            self.push_int(cell.int_value);
            return Ok(());
        }
        if cell.form == self.cfg.fm_str {
            if sub.is_empty() {
                self.push_str(cell.str_value.clone());
            } else {
                self.call_prop_eval_str_op(&cell.str_value, sub[0], &[], 0)?;
            }
            return Ok(());
        }
        if cell.form == self.cfg.fm_intlist {
            return self.intlist_dispatch_read(&cell.int_list, sub, &cell.element);
        }
        if cell.form == self.cfg.fm_strlist {
            if sub.is_empty() {
                self.push_element(cell.element.clone());
            } else if let Some((idx, rest)) = self.consume_array_sub_signed(sub) {
                let cur = usize::try_from(idx)
                    .ok()
                    .and_then(|idx| cell.str_list.get(idx).cloned())
                    .unwrap_or_default();
                if rest.is_empty() {
                    self.push_str(cur);
                } else {
                    self.call_prop_eval_str_op(&cur, rest[0], &[], 0)?;
                }
            } else if sub[0] == ELM_STRLIST_GET_SIZE {
                self.push_int(cell.str_list.len() as i32);
            } else {
                self.push_element(cell.element.clone());
            }
            return Ok(());
        }
        if matches!(
            cell.form,
            FM_INTREF | FM_STRREF | FM_INTLISTREF | FM_STRLISTREF
        ) {
            self.push_element(cell.element.clone());
            return Ok(());
        }
        if let Some((idx, rest)) = self.consume_array_sub(sub) {
            let slot = if let Some(slot) = cell.list_items.get(idx) {
                slot.clone()
            } else {
                let mut tmp = UserPropCell::new(
                    self.cfg.fm_list,
                    self.default_user_prop_slot_element(elm_code::code(full_elm[0]), idx),
                );
                tmp.form = self.cfg.fm_list;
                tmp
            };
            return self.push_user_prop_cell_result(&slot, rest, full_elm);
        }
        self.push_element(cell.element.clone());
        Ok(())
    }

    fn default_value_like(&self, v: &Value) -> Value {
        match v {
            Value::NamedArg { value, .. } => self.default_value_like(value),
            Value::Int(_) => Value::Int(0),
            Value::Str(_) => Value::Str(String::new()),
            Value::Element(_) => Value::Element(Vec::new()),
            Value::List(_) => Value::List(Vec::new()),
        }
    }
    fn call_scratch_from_args(&self, args: &[Value]) -> (Vec<i32>, Vec<String>) {
        let mut int_args = Self::blank_call_int_args_for(&self.ctx);
        let mut str_args = Self::blank_call_str_args_for(&self.ctx);
        let mut int_pos = 0usize;
        let mut str_pos = 0usize;
        for v in args {
            match v {
                Value::NamedArg { value, .. } => match value.as_ref() {
                    Value::Int(n) => {
                        if int_pos < int_args.len() {
                            int_args[int_pos] = *n as i32;
                            int_pos += 1;
                        }
                    }
                    Value::Str(s) => {
                        if str_pos < str_args.len() {
                            str_args[str_pos] = s.clone();
                            str_pos += 1;
                        }
                    }
                    _ => {}
                },
                Value::Int(n) => {
                    if int_pos < int_args.len() {
                        int_args[int_pos] = *n as i32;
                        int_pos += 1;
                    }
                }
                Value::Str(s) => {
                    if str_pos < str_args.len() {
                        str_args[str_pos] = s.clone();
                        str_pos += 1;
                    }
                }
                _ => {}
            }
        }
        (int_args, str_args)
    }

    fn call_array_marker(&self, code: i32) -> bool {
        let mapped = self.ctx.ids.elm_array;
        code == crate::runtime::forms::codes::ELM_ARRAY || (mapped >= 0 && code == mapped)
    }

    fn call_stack_depth(&self) -> usize {
        self.call_stack.len()
            + self
                .scene_stack
                .iter()
                .map(|scene| scene.call_stack.len())
                .sum::<usize>()
    }

    fn truncate_script_calls(&mut self, count: usize) -> Result<()> {
        let count = count.max(1);
        let depth = self.call_stack_depth();
        if count >= depth {
            return Ok(());
        }
        let outer_depth = depth - self.call_stack.len();
        if count > outer_depth {
            self.call_stack.truncate(count - outer_depth);
            return Ok(());
        }

        // Removing a farcall frame changes the live call's locals immediately,
        // but script execution remains in the current scene until RETURN.
        let mut remaining = count;
        let segment = self
            .scene_stack
            .iter()
            .position(|scene| {
                if remaining <= scene.call_stack.len() {
                    true
                } else {
                    remaining -= scene.call_stack.len();
                    false
                }
            })
            .expect("call depth includes the retained frame");

        let mut retained = self.scene_stack[segment].clone();
        retained.call_stack.truncate(remaining);
        let active = retained.call_stack.pop().expect("retained call frame");
        if let Some(caller) = retained.call_stack.last() {
            retained.stream.set_prg_cntr(caller.return_pc)?;
            retained.ret_form = caller.ret_form;
            retained.current_line_no = caller.return_line_no;
            retained.excall_proc = active.excall_proc;
            retained.frame_hook_proc = false;
        }
        self.scene_stack.truncate(segment);
        if !retained.call_stack.is_empty() {
            self.scene_stack.push(retained);
        }
        self.call_stack = vec![active];
        self.gosub_return_stack.clear();
        Ok(())
    }

    fn call_list_index_exists(&self, idx: i32) -> bool {
        usize::try_from(idx).is_ok_and(|idx| idx < self.call_stack_depth())
    }

    fn current_call_frame_index(&self) -> Option<usize> {
        if self.call_stack.is_empty() {
            None
        } else {
            Some(self.call_stack.len() - 1)
        }
    }

    fn find_call_prop_index_in_frame(&self, frame_idx: usize, call_prop_id: i32) -> Option<usize> {
        // C++ tnm_command_proc_call_prop() indexes the current call's
        // user_prop_list directly with the CALL_PROP code value:
        //   p_cur_call->user_prop_list[call_prop_id]
        // The stored C_elm_user_call_prop::prop_id is the declared property id
        // and is not the lookup key for CALL_PROP bytecode.
        if call_prop_id < 0 {
            return None;
        }
        let frame = self.call_stack.get(frame_idx)?;
        let idx = call_prop_id as usize;
        if idx < frame.user_props.len() {
            Some(idx)
        } else {
            None
        }
    }

    fn call_prop_element(prop_id: i32) -> Vec<i32> {
        vec![constants::elm::create(
            constants::elm::OWNER_CALL_PROP,
            0,
            prop_id,
        )]
    }

    fn call_prop_value_from_rhs(&self, rhs: &Value) -> (i32, CallPropValue) {
        match rhs {
            Value::NamedArg { value, .. } => self.call_prop_value_from_rhs(value),
            Value::Int(n) => (self.cfg.fm_int, CallPropValue::Int(*n as i32)),
            Value::Str(s) => (self.cfg.fm_str, CallPropValue::Str(s.clone())),
            Value::Element(e) => (self.cfg.fm_list, CallPropValue::Element(e.clone())),
            Value::List(_) => (self.cfg.fm_list, CallPropValue::Element(Vec::new())),
        }
    }

    fn ensure_call_prop_index_for_assign(
        &mut self,
        frame_idx: usize,
        call_prop_id: i32,
        rhs: &Value,
    ) -> Result<usize> {
        if let Some(idx) = self.find_call_prop_index_in_frame(frame_idx, call_prop_id) {
            return Ok(idx);
        }
        if call_prop_id < 0 {
            bail!("negative CALL_PROP id {}", call_prop_id);
        }

        // The original engine expects CALL_PROP ids to be dense list indexes
        // created by CD_DEC_PROP. If Rust reaches an assignment before a slot
        // exists, keep the same indexed layout rather than appending a slot with
        // a matching prop_id, because later CALL_PROP[0] must address slot 0.
        let (form, value) = self.call_prop_value_from_rhs(rhs);
        let target_idx = call_prop_id as usize;
        let frame = self
            .call_stack
            .get_mut(frame_idx)
            .ok_or_else(|| anyhow!("call stack frame out of range"))?;
        while frame.user_props.len() <= target_idx {
            let idx = frame.user_props.len() as i32;
            frame.user_props.push(CallProp {
                prop_id: idx,
                form: self.cfg.fm_list,
                decl_size: 0,
                element: Self::call_prop_element(idx),
                value: CallPropValue::Element(Self::call_prop_element(idx)),
            });
        }
        let prop = frame
            .user_props
            .get_mut(target_idx)
            .ok_or_else(|| anyhow!("CALL_PROP slot allocation failed"))?;
        prop.form = form;
        prop.element = Self::call_prop_element(call_prop_id);
        prop.value = value;
        Ok(target_idx)
    }

    fn is_direct_value_form(&self, form: i32) -> bool {
        form == self.cfg.fm_int
            || form == self.cfg.fm_str
            || form == self.cfg.fm_intlist
            || form == self.cfg.fm_strlist
    }

    fn call_prop_effective_element(&self, prop: &CallProp) -> Vec<i32> {
        match &prop.value {
            CallPropValue::Element(e) if !e.is_empty() => e.clone(),
            _ => prop.element.clone(),
        }
    }

    fn compose_call_prop_tail(&self, prop: &CallProp, sub: &[i32]) -> Option<Vec<i32>> {
        if sub.is_empty() || self.is_direct_value_form(prop.form) {
            return None;
        }
        let mut element = self.call_prop_effective_element(prop);
        if element.is_empty() {
            return None;
        }
        element.extend_from_slice(sub);
        Some(element)
    }

    fn compose_user_prop_tail(
        &self,
        prop_id: u16,
        cell: &UserPropCell,
        sub: &[i32],
    ) -> Option<Vec<i32>> {
        if sub.is_empty() || self.is_direct_value_form(cell.form) {
            return None;
        }
        if let Some((idx, rest)) = self.consume_array_sub(sub) {
            let slot = cell.list_items.get(idx)?;
            let default_slot = self.default_user_prop_slot_element(prop_id, idx);
            if slot.element.is_empty() || slot.element == default_slot {
                return None;
            }
            if rest.is_empty() || self.is_direct_value_form(slot.form) {
                return Some(slot.element.clone());
            }
            let mut element = slot.element.clone();
            element.extend_from_slice(rest);
            return Some(element);
        }

        let default_root = self.default_user_prop_element(prop_id, cell.form);
        if cell.element.is_empty() || cell.element == default_root {
            return None;
        }
        let mut element = cell.element.clone();
        element.extend_from_slice(sub);
        Some(element)
    }

    fn push_call_prop_result(
        &mut self,
        prop: &CallProp,
        sub: &[i32],
        full_elm: &[i32],
    ) -> Result<()> {
        use crate::runtime::forms::codes::{
            ELM_ARRAY, ELM_STRLIST_GET_SIZE, FM_INT, FM_INTLIST, FM_INTLISTREF, FM_INTREF, FM_STR,
            FM_STRLIST, FM_STRLISTREF, FM_STRREF,
        };

        let sub = if sub.len() == 1 && self.call_array_marker(sub[0]) {
            &[][..]
        } else {
            sub
        };
        match prop.form {
            FM_INT if sub.is_empty() => {
                if let CallPropValue::Int(n) = &prop.value {
                    self.push_int(*n);
                } else {
                    bail!("CALL_PROP int storage mismatch for {:?}", full_elm);
                }
            }
            FM_STR if sub.is_empty() => {
                if let CallPropValue::Str(s) = &prop.value {
                    self.push_str(s.clone());
                } else {
                    bail!("CALL_PROP str storage mismatch for {:?}", full_elm);
                }
            }
            FM_STR => {
                if let CallPropValue::Str(s) = &prop.value {
                    self.call_prop_eval_str_op(s, sub[0], &[], 0)?;
                } else {
                    bail!("CALL_PROP str storage mismatch for {:?}", full_elm);
                }
            }
            FM_INTLIST => {
                if let CallPropValue::IntList(v) = &prop.value {
                    self.intlist_dispatch_read(v, sub, &prop.element)?;
                } else {
                    bail!("CALL_PROP intlist storage mismatch for {:?}", full_elm);
                }
            }
            FM_STRLIST => {
                if let CallPropValue::StrList(v) = &prop.value {
                    if sub.is_empty() {
                        self.push_element(prop.element.clone());
                    } else if let Some((idx, rest)) = self.consume_array_sub_signed(sub) {
                        let current = usize::try_from(idx)
                            .ok()
                            .and_then(|idx| v.get(idx).cloned())
                            .unwrap_or_default();
                        if rest.is_empty() {
                            self.push_str(current);
                        } else {
                            self.call_prop_eval_str_op(&current, rest[0], &[], 0)?;
                        }
                    } else if sub[0] == ELM_STRLIST_GET_SIZE {
                        self.push_int(v.len() as i32);
                    } else {
                        self.push_element(prop.element.clone());
                    }
                } else {
                    bail!("CALL_PROP strlist storage mismatch for {:?}", full_elm);
                }
            }
            FM_INTREF | FM_STRREF if sub.is_empty() => {
                // C++ tnm_command_proc_prop() does not read the scalar here.
                // For every *_REF form it pushes the referenced element back to
                // the element stack. SiglusCompiler emits another CD_PROPERTY
                // when the expression actually needs a value, so resolving the
                // target recursively at this first step consumes one
                // dereference too early and corrupts the following stack shape.
                let target = self.call_prop_effective_element(prop);
                let default_target = Self::call_prop_element(prop.prop_id);
                if target.is_empty() || target == full_elm || target == default_target {
                    bail!(
                        "unbound scalar CALL_PROP reference form={} target={:?} access={:?}",
                        prop.form,
                        target,
                        full_elm
                    );
                }
                self.push_element(target);
            }
            FM_INTLISTREF | FM_STRLISTREF => {
                // Lists remain element-valued after dereference; their ARRAY and
                // list-command suffixes are dispatched through the target chain.
                self.push_element(self.call_prop_effective_element(prop));
            }
            FM_INTREF | FM_STRREF => {
                // A non-empty suffix should normally have been composed by
                // compose_call_prop_tail(). Keep a precise failure here rather
                // than silently returning the reference itself as a scalar.
                bail!(
                    "unsupported scalar CALL_PROP reference suffix form={} sub={:?} access={:?}",
                    prop.form,
                    sub,
                    full_elm
                );
            }
            _ if !sub.is_empty() => {
                self.push_element(prop.element.clone());
            }
            _ => {
                self.push_element(prop.element.clone());
            }
        }
        Ok(())
    }

    fn call_prop_eval_str_op(
        &mut self,
        current: &str,
        op: i32,
        params: &[Value],
        al_id: i32,
    ) -> Result<()> {
        use crate::runtime::forms::codes::str_op;
        match op {
            str_op::UPPER => self.push_str(crate::runtime::string_semantics::ascii_upper(current)),
            str_op::LOWER => self.push_str(crate::runtime::string_semantics::ascii_lower(current)),
            str_op::CNT => {
                self.push_int(crate::runtime::string_semantics::utf16_len(current) as i32)
            }
            str_op::LEN => {
                self.push_int(crate::runtime::string_semantics::display_width(current) as i32)
            }
            str_op::LEFT => {
                let len = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                self.push_str(crate::runtime::string_semantics::utf16_left(current, len));
            }
            str_op::LEFT_LEN => {
                let len = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                self.push_str(crate::runtime::string_semantics::left_by_display_width(
                    current, len,
                ));
            }
            str_op::RIGHT => {
                let len = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                self.push_str(crate::runtime::string_semantics::utf16_right(current, len));
            }
            str_op::RIGHT_LEN => {
                let len = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                self.push_str(crate::runtime::string_semantics::right_by_display_width(
                    current, len,
                ));
            }
            str_op::MID => {
                let start = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                if al_id == 0 || params.len() <= 1 {
                    self.push_str(crate::runtime::string_semantics::utf16_slice(
                        current, start, None,
                    ));
                } else {
                    let len = params.get(1).and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                    self.push_str(crate::runtime::string_semantics::utf16_slice(
                        current,
                        start,
                        Some(len),
                    ));
                }
            }
            str_op::MID_LEN => {
                let start = params.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                let len = if al_id == 0 || params.len() <= 1 {
                    None
                } else {
                    Some(params.get(1).and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize)
                };
                self.push_str(crate::runtime::string_semantics::mid_by_display_width(
                    current, start, len,
                ));
            }
            str_op::SEARCH => {
                let needle = params.first().and_then(|v| v.as_str()).unwrap_or("");
                self.push_int(
                    crate::runtime::string_semantics::search_ascii_case_insensitive(
                        current, needle,
                    )
                    .map(|v| v as i32)
                    .unwrap_or(-1),
                );
            }
            str_op::SEARCH_LAST => {
                let needle = params.first().and_then(|v| v.as_str()).unwrap_or("");
                self.push_int(
                    crate::runtime::string_semantics::rsearch_ascii_case_insensitive(
                        current, needle,
                    )
                    .map(|v| v as i32)
                    .unwrap_or(-1),
                );
            }
            str_op::GET_CODE => {
                let pos = params.first().and_then(|v| v.as_i64()).unwrap_or(0);
                self.push_int(
                    usize::try_from(pos)
                        .ok()
                        .and_then(|pos| {
                            crate::runtime::string_semantics::utf16_code_unit(current, pos)
                        })
                        .map(i32::from)
                        .unwrap_or(-1),
                );
            }
            str_op::TONUM => self.push_int(current.parse::<i32>().unwrap_or(0)),
            _ => bail!("unsupported CALL_PROP string op {}", op),
        }
        Ok(())
    }

    fn assign_call_prop_result(prop: &mut CallProp, sub: &[i32], rhs: Value) -> Result<()> {
        use crate::runtime::forms::codes::{
            ELM_ARRAY, FM_INT, FM_INTLIST, FM_INTLISTREF, FM_INTREF, FM_STR, FM_STRLIST,
            FM_STRLISTREF, FM_STRREF,
        };

        match prop.form {
            FM_INT if sub.is_empty() => match rhs {
                Value::Int(n) => {
                    prop.value = CallPropValue::Int(n as i32);
                }
                _ => bail!("unsupported CALL_PROP int assign sub={:?}", sub),
            },
            FM_STR if sub.is_empty() => match rhs {
                Value::Str(s) => {
                    prop.value = CallPropValue::Str(s);
                }
                _ => bail!("unsupported CALL_PROP str assign sub={:?}", sub),
            },
            FM_INTLIST if Self::int_list_view(sub).1.first() == Some(&ELM_ARRAY) => match rhs {
                Value::Int(n) => {
                    let (bit, tail) = Self::int_list_view(sub);
                    let index = *tail
                        .get(1)
                        .ok_or_else(|| anyhow!("missing intlist index"))?;
                    let mut dst = match std::mem::replace(
                        &mut prop.value,
                        CallPropValue::IntList(Vec::new()),
                    ) {
                        CallPropValue::IntList(v) => v,
                        other => {
                            prop.value = other;
                            bail!("CALL_PROP intlist storage mismatch");
                        }
                    };
                    if bit == 32 && index >= 0 && dst.len() <= index as usize {
                        dst.resize(index as usize + 1, 0);
                    }
                    Self::set_user_int_list_value(&mut dst, bit, index, n as i32);
                    prop.value = CallPropValue::IntList(dst);
                }
                _ => bail!("unsupported CALL_PROP intlist assign sub={:?}", sub),
            },
            FM_STRLIST if sub.len() >= 2 && sub[0] == ELM_ARRAY => match rhs {
                Value::Str(s) => {
                    let idx = sub[1].max(0) as usize;
                    let mut dst = match std::mem::replace(
                        &mut prop.value,
                        CallPropValue::StrList(Vec::new()),
                    ) {
                        CallPropValue::StrList(v) => v,
                        other => {
                            prop.value = other;
                            bail!("CALL_PROP strlist storage mismatch");
                        }
                    };
                    if dst.len() <= idx {
                        dst.resize_with(idx + 1, String::new);
                    }
                    dst[idx] = s;
                    prop.value = CallPropValue::StrList(dst);
                }
                _ => bail!("unsupported CALL_PROP strlist assign sub={:?}", sub),
            },
            FM_INTREF | FM_STRREF | FM_INTLISTREF | FM_STRLISTREF => match rhs {
                Value::Element(e) => {
                    prop.element = e.clone();
                    prop.value = CallPropValue::Element(e);
                }
                _ => bail!("unsupported CALL_PROP ref assign sub={:?}", sub),
            },
            _ => bail!(
                "unsupported call prop assign form={} sub={:?}",
                prop.form,
                sub
            ),
        }
        Ok(())
    }

    /// Views can be nested; like the native recursive dispatcher, the last
    /// width selector wins. All views refer to the same underlying words.
    fn int_list_view(mut sub: &[i32]) -> (i32, &[i32]) {
        use crate::runtime::forms::codes::*;
        let mut bit = 32;
        while let Some(first) = sub.first() {
            bit = match *first {
                ELM_INTLIST_BIT => 1,
                ELM_INTLIST_BIT2 => 2,
                ELM_INTLIST_BIT4 => 4,
                ELM_INTLIST_BIT8 => 8,
                ELM_INTLIST_BIT16 => 16,
                _ => break,
            };
            sub = &sub[1..];
        }
        (bit, sub)
    }

    fn set_user_int_list_value(values: &mut [i32], bit: i32, index: i32, value: i32) {
        if index < 0 || !matches!(bit, 1 | 2 | 4 | 8 | 16 | 32) {
            return;
        }
        let index = index as usize;
        if bit == 32 {
            if let Some(slot) = values.get_mut(index) {
                *slot = value;
            }
            return;
        }
        let per_word = 32usize / bit as usize;
        let Some(word) = values.get_mut(index / per_word) else {
            return;
        };
        let shift = (index % per_word) * bit as usize;
        let mask = ((1u32 << bit) - 1) << shift;
        let encoded = ((value as u32) << shift) & mask;
        *word = (((*word as u32) & !mask) | encoded) as i32;
    }

    fn get_user_int_list_value(values: &[i32], bit: i32, index: i32) -> Option<i32> {
        if index < 0 || !matches!(bit, 1 | 2 | 4 | 8 | 16 | 32) {
            return None;
        }
        let index = index as usize;
        if bit == 32 {
            return values.get(index).copied();
        }
        let per_word = 32usize / bit as usize;
        let word = *values.get(index / per_word)? as u32;
        let shift = (index % per_word) * bit as usize;
        Some(((word >> shift) & ((1u32 << bit) - 1)) as i32)
    }

    fn exec_user_prop_list_command(
        &mut self,
        prop_id: u16,
        sub: &[i32],
        al_id: i32,
        ret_form: i32,
        args: &[Value],
    ) -> Result<bool> {
        use crate::runtime::forms::codes::{
            ELM_INTLIST_BIT, ELM_INTLIST_BIT2, ELM_INTLIST_BIT4, ELM_INTLIST_BIT8,
            ELM_INTLIST_BIT16, ELM_INTLIST_CLEAR, ELM_INTLIST_GET_SIZE, ELM_INTLIST_INIT,
            ELM_INTLIST_RESIZE, ELM_INTLIST_SETS, ELM_STRLIST_GET_SIZE, ELM_STRLIST_INIT,
            ELM_STRLIST_RESIZE,
        };

        if sub.is_empty() {
            return Ok(false);
        }

        let (decl_form, decl_size) = self
            .user_prop_decl(prop_id)
            .unwrap_or((self.cfg.fm_list, 0));
        let mut cell = self
            .user_props
            .remove(&prop_id)
            .unwrap_or_else(|| self.default_user_prop_cell(prop_id));
        let form = cell.form;
        let mut handled = false;

        if form == self.cfg.fm_intlist {
            let mut bit = 32;
            let mut op = sub;
            if let Some(first) = op.first().copied() {
                bit = match first {
                    ELM_INTLIST_BIT => 1,
                    ELM_INTLIST_BIT2 => 2,
                    ELM_INTLIST_BIT4 => 4,
                    ELM_INTLIST_BIT8 => 8,
                    ELM_INTLIST_BIT16 => 16,
                    _ => 32,
                };
                if bit != 32 {
                    op = &op[1..];
                }
            }

            if op.len() >= 2 && self.call_array_marker(op[0]) {
                let index = op[1];
                if al_id == 0 {
                    if let Some(value) = Self::get_user_int_list_value(&cell.int_list, bit, index) {
                        self.push_int(value);
                    } else {
                        self.push_default_for_ret(ret_form);
                    }
                } else {
                    let value = args.first().and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    Self::set_user_int_list_value(&mut cell.int_list, bit, index, value);
                    self.push_default_for_ret(ret_form);
                }
                handled = true;
            } else if op.len() == 1 {
                match op[0] {
                    ELM_INTLIST_INIT => {
                        cell.form = decl_form;
                        cell.element = self.default_user_prop_element(prop_id, decl_form);
                        cell.int_list.clear();
                        cell.int_list.resize(decl_size, 0);
                        self.push_default_for_ret(ret_form);
                        handled = true;
                    }
                    ELM_INTLIST_RESIZE => {
                        let new_len =
                            args.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                        cell.int_list.resize(new_len, 0);
                        self.push_default_for_ret(ret_form);
                        handled = true;
                    }
                    ELM_INTLIST_GET_SIZE => {
                        let multiplier = 32 / bit;
                        self.push_int((cell.int_list.len() * multiplier as usize) as i32);
                        handled = true;
                    }
                    ELM_INTLIST_CLEAR => {
                        let start = args.get(0).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        let end =
                            args.get(1).and_then(|v| v.as_i64()).unwrap_or(start as i64) as i32;
                        let value = if al_id == 0 {
                            0
                        } else {
                            args.get(2).and_then(|v| v.as_i64()).unwrap_or(0) as i32
                        };
                        if start <= end {
                            for index in start..=end {
                                Self::set_user_int_list_value(
                                    &mut cell.int_list,
                                    bit,
                                    index,
                                    value,
                                );
                            }
                        }
                        self.push_default_for_ret(ret_form);
                        handled = true;
                    }
                    ELM_INTLIST_SETS => {
                        let mut index = args.get(0).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        for value in args.iter().skip(1) {
                            Self::set_user_int_list_value(
                                &mut cell.int_list,
                                bit,
                                index,
                                value.as_i64().unwrap_or(0) as i32,
                            );
                            index = index.saturating_add(1);
                        }
                        self.push_default_for_ret(ret_form);
                        handled = true;
                    }
                    _ => {}
                }
            }
        } else if form == self.cfg.fm_strlist {
            if sub.len() >= 2 && self.call_array_marker(sub[0]) {
                let index = sub[1];
                let value = usize::try_from(index)
                    .ok()
                    .and_then(|index| cell.str_list.get(index).cloned());
                if sub.len() == 2 {
                    if al_id == 0 {
                        if let Some(value) = value {
                            self.push_str(value);
                        } else {
                            self.push_default_for_ret(ret_form);
                        }
                    } else if let Ok(index) = usize::try_from(index) {
                        if let Some(slot) = cell.str_list.get_mut(index) {
                            *slot = args
                                .first()
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                        }
                        self.push_default_for_ret(ret_form);
                    } else {
                        self.push_default_for_ret(ret_form);
                    }
                } else if let Some(value) = value {
                    self.call_prop_eval_str_op(&value, sub[2], args, al_id)?;
                } else {
                    self.push_default_for_ret(ret_form);
                }
                handled = true;
            } else if sub.len() == 1 {
                match sub[0] {
                    ELM_STRLIST_INIT => {
                        cell.form = decl_form;
                        cell.element = self.default_user_prop_element(prop_id, decl_form);
                        cell.str_list.clear();
                        cell.str_list.resize_with(decl_size, String::new);
                        self.push_default_for_ret(ret_form);
                        handled = true;
                    }
                    ELM_STRLIST_RESIZE => {
                        let new_len =
                            args.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                        cell.str_list.resize_with(new_len, String::new);
                        self.push_default_for_ret(ret_form);
                        handled = true;
                    }
                    ELM_STRLIST_GET_SIZE => {
                        self.push_int(cell.str_list.len() as i32);
                        handled = true;
                    }
                    _ => {}
                }
            }
        }

        self.user_props.insert(prop_id, cell);
        Ok(handled)
    }

    fn exec_call_prop_command(
        &mut self,
        frame_idx: usize,
        prop_idx: usize,
        sub: &[i32],
        al_id: i32,
        ret_form: i32,
        args: &[Value],
    ) -> Result<()> {
        use crate::runtime::forms::codes::{
            ELM_ARRAY, ELM_INTLIST_BIT, ELM_INTLIST_BIT2, ELM_INTLIST_BIT4, ELM_INTLIST_BIT8,
            ELM_INTLIST_BIT16, ELM_INTLIST_CLEAR, ELM_INTLIST_GET_SIZE, ELM_INTLIST_INIT,
            ELM_INTLIST_RESIZE, ELM_INTLIST_SETS, ELM_STRLIST_GET_SIZE, ELM_STRLIST_INIT,
            ELM_STRLIST_RESIZE, FM_INT, FM_INTLIST, FM_INTLISTREF, FM_INTREF, FM_STR, FM_STRLIST,
            FM_STRLISTREF, FM_STRREF,
        };

        let (form, decl_size, mut value, mut element) = {
            let prop = self
                .call_stack
                .get(frame_idx)
                .and_then(|f| f.user_props.get(prop_idx))
                .ok_or_else(|| anyhow!("call prop frame/index out of range"))?;
            (
                prop.form,
                prop.decl_size,
                prop.value.clone(),
                prop.element.clone(),
            )
        };

        let mut write_back = false;

        if !sub.is_empty() && !self.is_direct_value_form(form) {
            let mut composed = match &value {
                CallPropValue::Element(e) if !e.is_empty() => e.clone(),
                _ => element.clone(),
            };
            if !composed.is_empty() {
                composed.extend_from_slice(sub);
                let mut owned_args = args.to_vec();
                self.exec_command(composed, al_id, ret_form, &mut owned_args)?;
                return Ok(());
            }
        }

        match form {
            FM_INT => {
                if sub.is_empty() {
                    if al_id == 0 {
                        match &value {
                            CallPropValue::Int(n) => self.push_int(*n),
                            _ => bail!("CALL_PROP int storage mismatch"),
                        }
                    } else {
                        let rhs = args.first().and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        value = CallPropValue::Int(rhs);
                        write_back = true;
                        self.push_default_for_ret(ret_form);
                    }
                } else {
                    self.push_element(element.clone());
                }
            }
            FM_STR => {
                let current = match &value {
                    CallPropValue::Str(s) => s.clone(),
                    _ => bail!("CALL_PROP str storage mismatch"),
                };
                if sub.is_empty() {
                    if al_id == 0 {
                        self.push_str(current);
                    } else {
                        let rhs = args
                            .first()
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        value = CallPropValue::Str(rhs);
                        write_back = true;
                        self.push_default_for_ret(ret_form);
                    }
                } else {
                    self.call_prop_eval_str_op(&current, sub[0], args, al_id)?;
                }
            }
            FM_INTLIST => {
                let mut list = match value {
                    CallPropValue::IntList(v) => v,
                    _ => bail!("CALL_PROP intlist storage mismatch"),
                };
                let (bit, tail) = Self::int_list_view(sub);
                let view_len = sub.len() - tail.len();
                let sub = tail;
                if sub.is_empty() {
                    let mut view = element.clone();
                    if view_len != 0 {
                        // Preserve the selected view when passed by reference.
                        let op = match bit {
                            1 => ELM_INTLIST_BIT,
                            2 => ELM_INTLIST_BIT2,
                            4 => ELM_INTLIST_BIT4,
                            8 => ELM_INTLIST_BIT8,
                            _ => ELM_INTLIST_BIT16,
                        };
                        view.push(op);
                    }
                    self.push_element(view);
                } else if sub.len() >= 2 && sub[0] == ELM_ARRAY {
                    let idx = sub[1];
                    if al_id == 0 {
                        self.push_int(Self::get_user_int_list_value(&list, bit, idx).unwrap_or(0));
                    } else {
                        let rhs = args.first().and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        if bit == 32 && idx >= 0 && list.len() <= idx as usize {
                            list.resize(idx as usize + 1, 0);
                        }
                        Self::set_user_int_list_value(&mut list, bit, idx, rhs);
                        write_back = true;
                        self.push_default_for_ret(ret_form);
                    }
                } else {
                    match sub[0] {
                        ELM_INTLIST_INIT => {
                            list.clear();
                            list.resize(decl_size, 0);
                            write_back = true;
                            self.push_default_for_ret(ret_form);
                        }
                        ELM_INTLIST_RESIZE => {
                            let new_len =
                                args.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                            list.resize(new_len, 0);
                            write_back = true;
                            self.push_default_for_ret(ret_form);
                        }
                        ELM_INTLIST_GET_SIZE => {
                            self.push_int((list.len() * (32 / bit) as usize) as i32)
                        }
                        ELM_INTLIST_CLEAR => {
                            let start =
                                args.get(0).and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                            let end =
                                args.get(1).and_then(|v| v.as_i64()).unwrap_or(-1).max(-1) as isize;
                            let clear_value = if al_id == 0 {
                                0
                            } else {
                                args.get(2).and_then(|v| v.as_i64()).unwrap_or(0) as i32
                            };
                            let view_size = list.len() * (32 / bit) as usize;
                            if view_size != 0 && end >= 0 {
                                let end = usize::min(end as usize, view_size - 1);
                                for i in start..=end {
                                    Self::set_user_int_list_value(
                                        &mut list,
                                        bit,
                                        i as i32,
                                        clear_value,
                                    );
                                }
                            }
                            write_back = true;
                            self.push_default_for_ret(ret_form);
                        }
                        ELM_INTLIST_SETS => {
                            let start = args.get(0).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                            for (off, v) in args.iter().skip(1).enumerate() {
                                let idx = start.saturating_add(off as i32);
                                if bit == 32 && idx >= 0 && list.len() <= idx as usize {
                                    list.resize(idx as usize + 1, 0);
                                }
                                Self::set_user_int_list_value(
                                    &mut list,
                                    bit,
                                    idx,
                                    v.as_i64().unwrap_or(0) as i32,
                                );
                            }
                            write_back = true;
                            self.push_default_for_ret(ret_form);
                        }
                        _ => bail!("unsupported CALL_PROP intlist op {:?}", sub),
                    }
                }
                value = CallPropValue::IntList(list);
            }
            FM_STRLIST => {
                let mut list = match value {
                    CallPropValue::StrList(v) => v,
                    _ => bail!("CALL_PROP strlist storage mismatch"),
                };
                if sub.is_empty() {
                    self.push_element(element.clone());
                } else if sub.len() >= 2 && sub[0] == ELM_ARRAY {
                    let idx = sub[1].max(0) as usize;
                    if list.len() <= idx {
                        list.resize_with(idx + 1, String::new);
                    }
                    if sub.len() == 2 {
                        if al_id == 0 {
                            self.push_str(list[idx].clone());
                        } else {
                            let rhs = args
                                .first()
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            list[idx] = rhs;
                            write_back = true;
                            self.push_default_for_ret(ret_form);
                        }
                    } else {
                        let current = list[idx].clone();
                        self.call_prop_eval_str_op(&current, sub[2], args, al_id)?;
                    }
                } else {
                    match sub[0] {
                        ELM_STRLIST_INIT => {
                            list.clear();
                            list.resize_with(decl_size, String::new);
                            write_back = true;
                            self.push_default_for_ret(ret_form);
                        }
                        ELM_STRLIST_RESIZE => {
                            let new_len =
                                args.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                            list.resize_with(new_len, String::new);
                            write_back = true;
                            self.push_default_for_ret(ret_form);
                        }
                        ELM_STRLIST_GET_SIZE => self.push_int(list.len() as i32),
                        _ => bail!("unsupported CALL_PROP strlist op {:?}", sub),
                    }
                }
                value = CallPropValue::StrList(list);
            }
            FM_INTREF | FM_STRREF | FM_INTLISTREF | FM_STRLISTREF => {
                if sub.is_empty() {
                    if al_id == 0 {
                        if let CallPropValue::Element(e) = &value {
                            if e.is_empty() {
                                self.push_element(element.clone());
                            } else {
                                self.push_element(e.clone());
                            }
                        } else {
                            self.push_element(element.clone());
                        }
                    } else {
                        let rhs = args.first().cloned().unwrap_or(Value::Element(Vec::new()));
                        match rhs {
                            Value::Element(e) => {
                                element = e.clone();
                                value = CallPropValue::Element(e);
                                write_back = true;
                            }
                            _ => bail!("CALL_PROP ref assign requires element"),
                        }
                        self.push_default_for_ret(ret_form);
                    }
                } else if let CallPropValue::Element(e) = &value {
                    if e.is_empty() {
                        self.push_element(element.clone());
                    } else {
                        self.push_element(e.clone());
                    }
                } else {
                    self.push_element(element.clone());
                }
            }
            _ => {
                if !sub.is_empty() || al_id == 0 {
                    self.push_element(element.clone());
                } else {
                    bail!("unsupported CALL_PROP form {}", form);
                }
            }
        }

        if write_back {
            let prop = self
                .call_stack
                .get_mut(frame_idx)
                .and_then(|f| f.user_props.get_mut(prop_idx))
                .ok_or_else(|| anyhow!("call prop frame/index out of range"))?;
            prop.value = value;
            prop.element = element;
        }
        Ok(())
    }

    fn exec_call_property(&mut self, elm: &[i32]) -> Result<bool> {
        if self.vm_trace_matches() {
            self.vm_trace(None, format_args!("exec_call_property elm={:?}", elm));
        }
        use crate::runtime::forms::codes::{
            ELM_CALL_K, ELM_CALL_L, ELM_GLOBAL_CUR_CALL, ELM_INTLIST_GET_SIZE,
            ELM_STRLIST_GET_SIZE, FM_CALL, FM_CALLLIST,
        };

        if elm.is_empty() {
            return Ok(false);
        }
        let head = elm[0];
        if head != FM_CALL && head != FM_CALLLIST
            && head != crate::runtime::forms::codes::ELM_GLOBAL_CALL
            && head != ELM_GLOBAL_CUR_CALL {
            return Ok(false);
        }

        let current_idx = self
            .current_call_frame_index()
            .ok_or_else(|| anyhow!("call stack underflow"))?;

        let tail: &[i32] = if matches!(head, FM_CALLLIST | crate::runtime::forms::codes::ELM_GLOBAL_CALL) {
            if elm.len() < 3 || !self.call_array_marker(elm[1]) {
                bail!("malformed CALLLIST access: {:?}", elm);
            }
            anyhow::ensure!(self.call_list_index_exists(elm[2]), "CALLLIST index out of range: {}", elm[2]);
            &elm[3..]
        } else {
            &elm[1..]
        };

        if tail.is_empty() {
            self.push_element(elm.to_vec());
            return Ok(true);
        }

        match tail[0] {
            ELM_CALL_L => {
                let sub = &tail[1..];
                if sub.is_empty() {
                    self.push_element(elm.to_vec());
                } else if sub.len() >= 2 && self.call_array_marker(sub[0]) {
                    let idx = usize::try_from(sub[1]).ok();
                    let v = idx
                        .and_then(|idx| self.call_stack[current_idx].int_args.get(idx))
                        .copied()
                        .unwrap_or(0);
                    self.push_int(v);
                } else if sub[0] == ELM_INTLIST_GET_SIZE {
                    self.push_int(self.call_stack[current_idx].int_args.len() as i32);
                } else {
                    self.push_element(elm[..elm.len() - sub.len()].to_vec());
                }
                return Ok(true);
            }
            ELM_CALL_K => {
                let sub = &tail[1..];
                if sub.is_empty() {
                    self.push_element(elm.to_vec());
                } else if sub.len() >= 2 && self.call_array_marker(sub[0]) {
                    let idx = usize::try_from(sub[1]).ok();
                    let v = idx
                        .and_then(|idx| self.call_stack[current_idx].str_args.get(idx))
                        .cloned()
                        .unwrap_or_default();
                    if sub.len() == 2 {
                        self.push_str(v);
                    } else {
                        self.call_prop_eval_str_op(&v, sub[2], &[], 0)?;
                    }
                } else if sub[0] == ELM_STRLIST_GET_SIZE {
                    self.push_int(self.call_stack[current_idx].str_args.len() as i32);
                } else {
                    self.push_element(elm[..elm.len() - sub.len()].to_vec());
                }
                return Ok(true);
            }
            _ => {}
        }

        if elm_code::owner(tail[0]) != elm_code::ELM_OWNER_CALL_PROP {
            bail!("invalid CALL property owner for {:?}", elm);
        }

        let call_prop_id = elm_code::code(tail[0]) as i32;
        let prop_idx = self
            .find_call_prop_index_in_frame(current_idx, call_prop_id)
            .ok_or_else(|| anyhow!("missing CALL_PROP id={} for {:?}", call_prop_id, elm))?;
        let prop = self.call_stack[current_idx].user_props[prop_idx].clone();
        let sub = &tail[1..];
        if let Some(composed) = self.compose_call_prop_tail(&prop, sub) {
            self.exec_property(composed)?;
            return Ok(true);
        }
        self.push_call_prop_result(&prop, sub, elm)?;
        Ok(true)
    }

    fn exec_call_assign(&mut self, elm: &[i32], al_id: i32, rhs: Value) -> Result<bool> {
        use crate::runtime::forms::codes::{
            ELM_CALL_K, ELM_CALL_L, ELM_GLOBAL_CUR_CALL, FM_CALL, FM_CALLLIST,
        };

        if elm.is_empty() {
            return Ok(false);
        }
        let head = elm[0];
        if head != FM_CALL && head != FM_CALLLIST
            && head != crate::runtime::forms::codes::ELM_GLOBAL_CALL
            && head != ELM_GLOBAL_CUR_CALL {
            return Ok(false);
        }

        let current_idx = match self.current_call_frame_index() {
            Some(v) => v,
            None => return Ok(true),
        };

        let tail: &[i32] = if matches!(head, FM_CALLLIST | crate::runtime::forms::codes::ELM_GLOBAL_CALL) {
            if elm.len() < 3 || !self.call_array_marker(elm[1]) {
                bail!("malformed CALLLIST assign: {:?}", elm);
            }
            anyhow::ensure!(self.call_list_index_exists(elm[2]), "CALLLIST index out of range: {}", elm[2]);
            &elm[3..]
        } else {
            &elm[1..]
        };

        if tail.is_empty() {
            return Ok(true);
        }

        match tail[0] {
            ELM_CALL_L => {
                let sub = &tail[1..];
                if sub.len() >= 2 && self.call_array_marker(sub[0]) {
                    if let (Ok(idx), Value::Int(n)) = (usize::try_from(sub[1]), rhs) {
                        let len = self.call_stack[current_idx].int_args.len();
                        let old = self.call_stack[current_idx].int_args.get(idx).copied();
                        self.vm_trace(
                            None,
                            format_args!(
                                "CALL.L assign frame={} idx={} len={} old={:?} new={}",
                                current_idx, idx, len, old, n
                            ),
                        );
                        if let Some(slot) = self.call_stack[current_idx].int_args.get_mut(idx) {
                            *slot = n as i32;
                        }
                    }
                }
                return Ok(true);
            }
            ELM_CALL_K => {
                let sub = &tail[1..];
                if sub.len() >= 2 && self.call_array_marker(sub[0]) {
                    if let (Ok(idx), Value::Str(s)) = (usize::try_from(sub[1]), rhs) {
                        let len = self.call_stack[current_idx].str_args.len();
                        let old = self.call_stack[current_idx].str_args.get(idx).cloned();
                        self.vm_trace(
                            None,
                            format_args!(
                                "CALL.K assign frame={} idx={} len={} old={:?} new={:?}",
                                current_idx, idx, len, old, s
                            ),
                        );
                        if let Some(slot) = self.call_stack[current_idx].str_args.get_mut(idx) {
                            *slot = s;
                        }
                    }
                }
                return Ok(true);
            }
            _ => {}
        }

        if elm_code::owner(tail[0]) != elm_code::ELM_OWNER_CALL_PROP {
            bail!("invalid CALL assign owner for {:?}", elm);
        }
        let call_prop_id = elm_code::code(tail[0]) as i32;
        let sub = &tail[1..];
        let prop_idx = self.ensure_call_prop_index_for_assign(current_idx, call_prop_id, &rhs)?;
        let prop_for_compose = self.call_stack[current_idx].user_props[prop_idx].clone();
        if let Some(composed) = self.compose_call_prop_tail(&prop_for_compose, sub) {
            self.exec_assign(composed, al_id, rhs)?;
            return Ok(true);
        }

        if sub.is_empty()
            && matches!(
                prop_for_compose.form,
                crate::runtime::forms::codes::FM_INTREF | crate::runtime::forms::codes::FM_STRREF
            )
        {
            // Assignment to a scalar ref writes through to the referenced
            // element. Rebinding the CALL_PROP itself would lose the caller's
            // variable and contradict the compiler's STRREF/INTREF assignment
            // encoding (left form remains *REF, right form is scalar).
            let target = self.call_prop_effective_element(&prop_for_compose);
            let default_target = Self::call_prop_element(prop_for_compose.prop_id);
            if target.is_empty() || target == elm || target == default_target {
                bail!(
                    "unbound scalar CALL_PROP assignment form={} target={:?} access={:?}",
                    prop_for_compose.form,
                    target,
                    elm
                );
            }
            self.exec_assign(target, al_id, rhs)?;
            return Ok(true);
        }

        let frame = &mut self.call_stack[current_idx];
        let prop = frame
            .user_props
            .get_mut(prop_idx)
            .ok_or_else(|| anyhow!("missing CALL_PROP slot assign id={}", call_prop_id))?;
        Self::assign_call_prop_result(prop, sub, rhs)?;
        Ok(true)
    }

    fn exec_call_command(
        &mut self,
        elm: &[i32],
        al_id: i32,
        ret_form: i32,
        args: &[Value],
    ) -> Result<bool> {
        use crate::runtime::forms::codes::{
            ELM_ARRAY, ELM_CALL_K, ELM_CALL_L, ELM_GLOBAL_CUR_CALL, ELM_INTLIST_CLEAR,
            ELM_INTLIST_GET_SIZE, ELM_INTLIST_INIT, ELM_INTLIST_RESIZE, ELM_INTLIST_SETS,
            ELM_STRLIST_GET_SIZE, ELM_STRLIST_INIT, ELM_STRLIST_RESIZE, FM_CALL, FM_CALLLIST,
        };

        if elm.is_empty() {
            return Ok(false);
        }
        let head = elm[0];
        if head != FM_CALL && head != FM_CALLLIST
            && head != crate::runtime::forms::codes::ELM_GLOBAL_CALL
            && head != ELM_GLOBAL_CUR_CALL {
            return Ok(false);
        }

        let current_idx = match self.current_call_frame_index() {
            Some(v) => v,
            None => {
                self.push_default_for_ret(ret_form);
                return Ok(true);
            }
        };

        let tail: &[i32] = if matches!(head, FM_CALLLIST | crate::runtime::forms::codes::ELM_GLOBAL_CALL) {
            if elm.len() < 3 || !self.call_array_marker(elm[1]) {
                self.push_default_for_ret(ret_form);
                return Ok(true);
            }
            if !self.call_list_index_exists(elm[2]) {
                self.push_default_for_ret(ret_form);
                return Ok(true);
            };
            &elm[3..]
        } else {
            &elm[1..]
        };

        if tail.is_empty() {
            self.push_default_for_ret(ret_form);
            return Ok(true);
        }

        match tail[0] {
            ELM_CALL_L => {
                let sub = &tail[1..];
                if sub.is_empty() {
                    self.push_default_for_ret(ret_form);
                    return Ok(true);
                }
                if sub.len() >= 2 && self.call_array_marker(sub[0]) {
                    let idx = usize::try_from(sub[1]).ok();
                    if al_id == 1 {
                        let rhs = args.first().and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                        if let Some(slot) =
                            idx.and_then(|idx| self.call_stack[current_idx].int_args.get_mut(idx))
                        {
                            *slot = rhs;
                        }
                        self.push_default_for_ret(ret_form);
                    } else {
                        let value = idx
                            .and_then(|idx| self.call_stack[current_idx].int_args.get(idx))
                            .copied()
                            .unwrap_or(0);
                        self.push_int(value);
                    }
                    return Ok(true);
                }
                match sub[0] {
                    ELM_INTLIST_INIT => {
                        let values = Self::blank_call_int_args_for(&self.ctx);
                        self.call_stack[current_idx].int_args = values;
                    }
                    ELM_INTLIST_RESIZE => {
                        let new_len =
                            args.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                        self.call_stack[current_idx].int_args.resize(new_len, 0);
                    }
                    ELM_INTLIST_GET_SIZE => {
                        self.push_int(self.call_stack[current_idx].int_args.len() as i32);
                    }
                    ELM_INTLIST_CLEAR => {
                        let start = args.get(0).and_then(|v| v.as_i64()).unwrap_or(0);
                        let end = args.get(1).and_then(|v| v.as_i64()).unwrap_or(start);
                        let value = if al_id == 0 {
                            0
                        } else {
                            args.get(2).and_then(|v| v.as_i64()).unwrap_or(0) as i32
                        };
                        if start <= end {
                            let frame = &mut self.call_stack[current_idx];
                            for index in start..=end {
                                if let Ok(index) = usize::try_from(index) {
                                    if let Some(slot) = frame.int_args.get_mut(index) {
                                        *slot = value;
                                    }
                                }
                            }
                        }
                    }
                    ELM_INTLIST_SETS => {
                        let start = args.get(0).and_then(|v| v.as_i64()).unwrap_or(0);
                        let frame = &mut self.call_stack[current_idx];
                        for (offset, value) in args.iter().skip(1).enumerate() {
                            let Some(index) = start.checked_add(offset as i64) else {
                                break;
                            };
                            if let Ok(index) = usize::try_from(index) {
                                if let Some(slot) = frame.int_args.get_mut(index) {
                                    *slot = value.as_i64().unwrap_or(0) as i32;
                                }
                            }
                        }
                    }
                    _ => self.push_default_for_ret(ret_form),
                }
                return Ok(true);
            }
            ELM_CALL_K => {
                let sub = &tail[1..];
                if sub.is_empty() {
                    self.push_default_for_ret(ret_form);
                    return Ok(true);
                }
                if sub.len() >= 2 && self.call_array_marker(sub[0]) {
                    let idx = usize::try_from(sub[1]).ok();
                    if sub.len() == 2 {
                        if al_id == 1 {
                            let rhs = args
                                .first()
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if let Some(slot) = idx
                                .and_then(|idx| self.call_stack[current_idx].str_args.get_mut(idx))
                            {
                                *slot = rhs;
                            }
                            self.push_default_for_ret(ret_form);
                        } else {
                            let value = idx
                                .and_then(|idx| self.call_stack[current_idx].str_args.get(idx))
                                .cloned()
                                .unwrap_or_default();
                            self.push_str(value);
                        }
                    } else {
                        let value = idx
                            .and_then(|idx| self.call_stack[current_idx].str_args.get(idx))
                            .cloned()
                            .unwrap_or_default();
                        self.call_prop_eval_str_op(&value, sub[2], args, al_id)?;
                    }
                    return Ok(true);
                }
                match sub[0] {
                    ELM_STRLIST_INIT => {
                        let values = Self::blank_call_str_args_for(&self.ctx);
                        self.call_stack[current_idx].str_args = values;
                    }
                    ELM_STRLIST_RESIZE => {
                        let new_len =
                            args.first().and_then(|v| v.as_i64()).unwrap_or(0).max(0) as usize;
                        self.call_stack[current_idx]
                            .str_args
                            .resize_with(new_len, String::new);
                    }
                    ELM_STRLIST_GET_SIZE => {
                        self.push_int(self.call_stack[current_idx].str_args.len() as i32);
                    }
                    _ => self.push_default_for_ret(ret_form),
                }
                return Ok(true);
            }
            _ => {
                if elm_code::owner(tail[0]) == elm_code::ELM_OWNER_CALL_PROP {
                    let call_prop_id = elm_code::code(tail[0]) as i32;
                    let prop_idx = self
                        .find_call_prop_index_in_frame(current_idx, call_prop_id)
                        .ok_or_else(|| {
                            anyhow!(
                                "missing CALL_PROP command id={} for {:?}",
                                call_prop_id,
                                elm
                            )
                        })?;
                    self.exec_call_prop_command(
                        current_idx,
                        prop_idx,
                        &tail[1..],
                        al_id,
                        ret_form,
                        args,
                    )?;
                    return Ok(true);
                }
                bail!("unsupported CALL command chain {:?}", elm);
            }
        }
    }

    fn push_property_value(&mut self, v: Value, array_idx: Option<usize>) {
        match v {
            Value::NamedArg { value, .. } => self.push_property_value(*value, array_idx),
            Value::Int(n) => self.push_int(n as i32),
            Value::Str(s) => self.push_str(s),
            Value::Element(elm) => self.push_element(elm),
            Value::List(items) => {
                if let Some(i) = array_idx {
                    if let Some(item) = items.get(i).cloned() {
                        self.push_property_value(item, None);
                    } else {
                        self.push_int(0);
                    }
                } else {
                    panic!("raw Value::List used as property result; expected runtime ref");
                }
            }
        }
    }

    fn assign_user_prop(&mut self, prop_id: u16, array_idx: Option<usize>, rhs: Value) {
        let decl = self
            .user_prop_decl(prop_id)
            .unwrap_or((self.cfg.fm_list, 0));
        if let Some(i) = array_idx {
            let slot_element = self.default_user_prop_slot_element(prop_id, i);
            let default_entry = self.default_user_prop_cell(prop_id);
            let existing_form = self
                .user_props
                .get(&prop_id)
                .map(|e| e.form)
                .unwrap_or(default_entry.form);
            if existing_form == self.cfg.fm_intlist {
                let entry = self.user_props.entry(prop_id).or_insert(default_entry);
                if let Some(slot) = entry.int_list.get_mut(i) {
                    *slot = rhs.as_i64().unwrap_or(0) as i32;
                }
                return;
            }
            if existing_form == self.cfg.fm_strlist {
                let entry = self.user_props.entry(prop_id).or_insert(default_entry);
                if let Some(slot) = entry.str_list.get_mut(i) {
                    *slot = rhs.as_str().unwrap_or("").to_string();
                }
                return;
            }
            let list_form = self.cfg.fm_list;
            let new_slot =
                self.user_prop_cell_from_value(rhs, list_form, slot_element, Some(prop_id));
            let head = constants::elm::create(constants::elm::OWNER_USER_PROP, 0, prop_id as i32);
            let elm_array = self.ctx.ids.elm_array;
            let entry = self.user_props.entry(prop_id).or_insert(default_entry);
            if entry.list_items.len() <= i {
                let cur = entry.list_items.len();
                entry
                    .list_items
                    .resize_with(i + 1, || UserPropCell::new(list_form, Vec::new()));
                for idx in cur..entry.list_items.len() {
                    entry.list_items[idx].form = list_form;
                    entry.list_items[idx].element = vec![head, elm_array, idx as i32];
                }
            }
            entry.list_items[i] = new_slot;
        } else {
            let element = self.default_user_prop_element(prop_id, decl.0);
            let cell = self.user_prop_cell_from_value(rhs, decl.0, element, Some(prop_id));
            self.user_props.insert(prop_id, cell);
        }
    }

    fn exec_copy_element(&mut self) -> Result<()> {
        let start = match self.element_points.last().copied() {
            Some(v) => v,
            None => {
                self.vm_trace(None, "COPY_ELM missing prior ELM_POINT");
                return Err(anyhow!("COPY_ELM without a prior ELM_POINT"));
            }
        };
        if start > self.int_stack.len() {
            self.vm_trace(
                None,
                format_args!(
                    "COPY_ELM invalid start={} len={}",
                    start,
                    self.int_stack.len()
                ),
            );
            bail!(
                "invalid element point start={start} len={}",
                self.int_stack.len()
            );
        }
        let slice = self.int_stack[start..].to_vec();
        if Self::sg_mwnd_object_trace_enabled() && Self::sg_mwnd_chain_interesting(&slice) {
            self.sg_mwnd_object_trace(format!(
                "COPY_ELM slice={:?} before_current_chain={:?} before_current_stage_object={:?}",
                slice, self.ctx.globals.current_object_chain, self.ctx.globals.current_stage_object
            ));
        }
        self.element_points.push(self.int_stack.len());
        self.int_stack.extend_from_slice(&slice);
        if self.vm_trace_matches() {
            self.vm_trace(None, format_args!("COPY_ELM copied {:?}", slice));
        }
        Ok(())
    }

    fn pop_value_for_form(&mut self, form_code: i32) -> Result<Value> {
        if form_code == self.cfg.fm_void {
            return Ok(Value::Int(0));
        }
        if form_code == self.cfg.fm_int {
            return Ok(Value::Int(self.pop_int()? as i64));
        }
        if form_code == self.cfg.fm_str {
            return Ok(Value::Str(self.pop_str()?));
        }
        if form_code == self.cfg.fm_label {
            return Ok(Value::Int(self.pop_int()? as i64));
        }
        if form_code == self.cfg.fm_list {
            let nested = self.pop_arg_list()?;
            return Ok(Value::List(nested));
        }
        // ifc_stack.cpp passes OBJECT by element path. CREATE_COPY_FROM
        // resolves that path against the stage when the command executes.
        if form_code == codes::FM_OBJECT {
            return Ok(Value::Element(self.pop_element()?));
        }

        // Unknown form: treat as element.
        self.trace_unknown_form(form_code, "pop_value_for_form");
        Ok(Value::Element(self.pop_element()?))
    }

    fn pop_arg_list(&mut self) -> Result<Vec<Value>> {
        let arg_cnt_i32 = self.stream.pop_i32()?;
        if arg_cnt_i32 < 0 {
            bail!("negative arg_cnt={arg_cnt_i32}");
        }
        let arg_cnt = arg_cnt_i32 as usize;
        let mut out: Vec<Value> = vec![Value::Int(0); arg_cnt];

        // The original fills from the end (stack pop order).
        for i in (0..arg_cnt).rev() {
            let form_code = self.stream.pop_i32()?;
            let v = self.pop_value_for_form(form_code)?;
            out[i] = v;
        }
        Ok(out)
    }

    fn exec_push(&mut self, form_code: i32) -> Result<()> {
        if form_code == self.cfg.fm_void {
            return Ok(());
        }
        if form_code == self.cfg.fm_int {
            let v = self.stream.pop_i32()?;
            self.push_int(v);
            return Ok(());
        }
        if form_code == self.cfg.fm_str {
            let s = self.stream.pop_str()?;
            self.push_str(s);
            return Ok(());
        }

        // Other forms are not pushed by CD_PUSH in the fork.
        self.trace_unknown_form(form_code, "exec_push");
        Ok(())
    }

    fn exec_pop(&mut self, form_code: i32) -> Result<()> {
        if form_code == self.cfg.fm_void {
            return Ok(());
        }
        if form_code == self.cfg.fm_int {
            let _ = self.pop_int()?;
            return Ok(());
        }
        if form_code == self.cfg.fm_str {
            let _ = self.pop_str()?;
            return Ok(());
        }

        self.trace_unknown_form(form_code, "exec_pop");
        Ok(())
    }

    fn exec_copy(&mut self, form_code: i32) -> Result<()> {
        if form_code == self.cfg.fm_void {
            return Ok(());
        }
        if form_code == self.cfg.fm_int {
            let v = self.peek_int()?;
            self.push_int(v);
            return Ok(());
        }
        if form_code == self.cfg.fm_str {
            let s = self.peek_str()?;
            self.push_str(s);
            return Ok(());
        }

        // Original CD_COPY only handles scalar INT/STR forms.
        self.trace_unknown_form(form_code, "exec_copy");
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Command/Property dispatch bridging
    // ---------------------------------------------------------------------

    fn canonical_runtime_form_id(&self, form_id: u32) -> u32 {
        let ids = &self.ctx.ids;

        // EXCALL forwards its private STAGE as (global STAGE ^ 0x4000).
        // Dispatch it through the normal STAGE handler while keeping the raw
        // owner in ctx.vm_call.element[0], which stage::dispatch uses to pick
        // the correct storage container.
        if crate::runtime::forms::stage::is_stage_form_id(&self.ctx, form_id as i32) {
            return constants::global_form::STAGE_ALT;
        }
        if constants::matches_form_id(form_id, ids.form_global_mov, constants::global_form::MOV) {
            return constants::global_form::MOV;
        }
        if constants::matches_form_id(form_id, ids.form_global_bgm, constants::global_form::BGM) {
            return constants::global_form::BGM;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_bgm_table,
            constants::global_form::BGMTABLE,
        ) {
            return constants::global_form::BGMTABLE;
        }
        if constants::matches_form_id(form_id, ids.form_global_math, constants::global_form::MATH) {
            return constants::global_form::MATH;
        }
        if constants::matches_form_id(form_id, ids.form_global_pcm, constants::global_form::PCM) {
            return constants::global_form::PCM;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_pcmch,
            constants::global_form::PCMCH,
        ) {
            return constants::global_form::PCMCH;
        }
        if constants::matches_form_id(form_id, ids.form_global_se, constants::global_form::SE) {
            return constants::global_form::SE;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_pcm_event,
            constants::global_form::PCMEVENT,
        ) {
            return constants::global_form::PCMEVENT;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_excall,
            constants::global_form::EXCALL,
        ) {
            return constants::global_form::EXCALL;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_screen,
            constants::global_form::SCREEN,
        ) {
            return constants::global_form::SCREEN;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_msgbk,
            constants::global_form::MSGBK,
        ) {
            return constants::global_form::MSGBK;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_koe_st,
            constants::global_form::KOE_ST,
        ) {
            return constants::global_form::KOE_ST;
        }
        if constants::matches_form_id(form_id, ids.form_global_key, constants::global_form::KEY) {
            return constants::global_form::KEY;
        }
        if form_id == constants::global_form::COUNTER {
            return constants::global_form::COUNTER;
        }
        if constants::matches_form_id(
            form_id,
            ids.form_global_frame_action,
            constants::global_form::FRAME_ACTION,
        ) {
            return constants::global_form::FRAME_ACTION;
        }
        if form_id == constants::global_form::TIMEWAIT {
            return constants::global_form::TIMEWAIT;
        }
        if form_id == constants::global_form::TIMEWAIT_KEY {
            return constants::global_form::TIMEWAIT_KEY;
        }

        form_id
    }

    fn sg_mwnd_object_trace_enabled() -> bool {
        crate::perf_flags::is_set("SG_DEBUG")
    }

    fn sg_mwnd_object_trace(&self, msg: impl AsRef<str>) {
        if Self::sg_mwnd_object_trace_enabled() {
            eprintln!("[SG_DEBUG][MWND_OBJECT_TRACE][VM] {}", msg.as_ref());
        }
    }

    fn sg_mwnd_chain_interesting(elm: &[i32]) -> bool {
        elm.iter().any(|v| {
            *v == crate::runtime::forms::codes::STAGE_ELM_MWND
                || *v == crate::runtime::forms::codes::STAGE_ELM_BTNSELITEM
                || *v == crate::runtime::forms::codes::elm_value::MWND_OBJECT
                || *v == crate::runtime::forms::codes::elm_value::MWND_BUTTON
                || *v == crate::runtime::forms::codes::elm_value::MWND_FACE
                || *v == crate::runtime::forms::codes::ELM_BTNSELITEM_OBJECT
                || *v == crate::runtime::forms::codes::elm_value::OBJECT_CHILD
                || *v == crate::runtime::forms::codes::elm_value::OBJECT_CREATE
                || *v == crate::runtime::forms::codes::elm_value::OBJECT_CREATE_RECT
                || *v == crate::runtime::forms::codes::elm_value::OBJECT_CREATE_STRING
                || *v == crate::runtime::forms::codes::elm_value::OBJECT_FRAME_ACTION
                || *v == crate::runtime::forms::codes::elm_value::OBJECT_FRAME_ACTION_CH
        })
    }

    fn is_global_indexed_list_head(&self, head: i32) -> bool {
        if head < 0 {
            return false;
        }
        let head = head as u32;
        crate::runtime::constants::global_form::INT_LIST_FORMS.contains(&head)
            || crate::runtime::constants::global_form::STR_LIST_FORMS.contains(&head)
    }

    fn is_global_indexed_list_chain(&self, elm: &[i32]) -> bool {
        if elm.len() < 3 || !self.is_global_indexed_list_head(elm[0]) {
            return false;
        }
        elm[1] == self.ctx.ids.elm_array || elm[1] == crate::runtime::forms::codes::ELM_ARRAY
    }

    fn current_object_chain_has_child_index(&self, child_idx: i32) -> bool {
        if child_idx < 0 {
            return false;
        }
        let Some(chain) = self.ctx.globals.current_object_chain.as_ref() else {
            return false;
        };
        let Some(raw_stage_form) = chain.first().copied() else {
            return false;
        };
        let stage_form = raw_stage_form;
        if !crate::runtime::forms::stage::is_stage_form_id(&self.ctx, stage_form) {
            return false;
        }
        let stage_form = crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, stage_form);
        let elm_array = if self.ctx.ids.elm_array != 0 {
            self.ctx.ids.elm_array
        } else {
            crate::runtime::forms::codes::ELM_ARRAY
        };
        let stage_object = if self.ctx.ids.stage_elm_object != 0 {
            self.ctx.ids.stage_elm_object
        } else {
            crate::runtime::forms::codes::STAGE_ELM_OBJECT
        };
        if chain.len() < 6
            || crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, chain[0])
                != stage_form
            || chain[1] != elm_array
            || chain[2] < 0
        {
            return false;
        }

        let stage_idx = chain[2] as i64;
        let Some(stage_state) = self.ctx.globals.stage_forms.get(&stage_form) else {
            return false;
        };

        fn descend_child_chain<'a>(
            mut obj: &'a crate::runtime::globals::ObjectState,
            chain: &[i32],
            mut pos: usize,
            elm_array: i32,
        ) -> Option<&'a crate::runtime::globals::ObjectState> {
            let object_child = crate::runtime::forms::codes::elm_value::OBJECT_CHILD;
            while pos + 2 < chain.len() {
                if chain[pos] == object_child && chain[pos + 1] == elm_array && chain[pos + 2] >= 0
                {
                    let idx = chain[pos + 2] as usize;
                    obj = obj.runtime.child_objects.get(idx)?;
                    pos += 3;
                } else {
                    break;
                }
            }
            Some(obj)
        }

        let current_obj = (|| -> Option<&crate::runtime::globals::ObjectState> {
            if chain[3] == stage_object {
                if chain[4] != elm_array || chain[5] < 0 {
                    return None;
                }
                let top_idx = chain[5] as usize;
                let list = stage_state.object_lists.get(&stage_idx)?;
                let obj = list.get(top_idx)?;
                descend_child_chain(obj, chain, 6, elm_array)
            } else if chain[3] == crate::runtime::forms::codes::STAGE_ELM_MWND {
                if chain.len() < 9
                    || chain[4] != elm_array
                    || chain[5] < 0
                    || chain[7] != elm_array
                    || chain[8] < 0
                {
                    return None;
                }
                let mwnd_idx = chain[5] as usize;
                let selector = chain[6];
                let obj_idx = chain[8] as usize;
                let mwnds = stage_state.mwnd_lists.get(&stage_idx)?;
                let mwnd = mwnds.get(mwnd_idx)?;
                let list = if selector == constants::MWND_BUTTON {
                    &mwnd.button_list
                } else if selector == constants::MWND_FACE {
                    &mwnd.face_list
                } else if selector == constants::MWND_OBJECT {
                    &mwnd.object_list
                } else {
                    return None;
                };
                let obj = list.get(obj_idx)?;
                descend_child_chain(obj, chain, 9, elm_array)
            } else if chain[3] == crate::runtime::forms::codes::STAGE_ELM_BTNSELITEM {
                if chain.len() < 9
                    || chain[4] != elm_array
                    || chain[5] < 0
                    || chain[7] != elm_array
                    || chain[8] < 0
                {
                    return None;
                }
                if chain[6] != crate::runtime::forms::codes::ELM_BTNSELITEM_OBJECT {
                    return None;
                }
                let item_idx = chain[5] as usize;
                let obj_idx = chain[8] as usize;
                let items = stage_state.btnselitem_lists.get(&stage_idx)?;
                let item = items.get(item_idx)?;
                let obj = item.object_list.get(obj_idx)?;
                descend_child_chain(obj, chain, 9, elm_array)
            } else {
                None
            }
        })();

        let Some(current_obj) = current_obj else {
            return false;
        };
        (child_idx as usize) < current_obj.runtime.child_objects.len()
    }

    fn object_array_property_op(&self, op: i32) -> bool {
        let ids = &self.ctx.ids;
        op == crate::runtime::forms::codes::elm_value::OBJECT_CHILD
            || (ids.obj_x_rep != 0 && op == ids.obj_x_rep)
            || (ids.obj_y_rep != 0 && op == ids.obj_y_rep)
            || (ids.obj_z_rep != 0 && op == ids.obj_z_rep)
            || (ids.obj_tr_rep != 0 && op == ids.obj_tr_rep)
            || (ids.obj_f != 0 && op == ids.obj_f)
            || (ids.obj_frame_action_ch != 0 && op == ids.obj_frame_action_ch)
    }

    fn is_current_object_child_tail(&self, elm: &[i32]) -> bool {
        if elm.len() < 2 {
            return false;
        }
        if elm[0] < 0 {
            return false;
        }
        if elm[1] != self.ctx.ids.elm_array && elm[1] != crate::runtime::forms::codes::ELM_ARRAY {
            return false;
        }
        if self.object_array_property_op(elm[0]) {
            return false;
        }
        if elm.len() == 2 {
            return true;
        }
        if self.object_array_property_op(elm[2]) {
            return elm[2] == crate::runtime::forms::codes::elm_value::OBJECT_CHILD;
        }
        elm[2] == self.ctx.ids.elm_array
            || elm[2] == crate::runtime::forms::codes::ELM_ARRAY
            || elm[2] == crate::runtime::forms::codes::ELM_UP
            || self.compact_object_op_allowed(elm[2])
    }

    fn global_indexed_list_must_dispatch_direct(&self, elm: &[i32]) -> bool {
        // Explicit global flag/name roots take precedence over compact-object
        // and parent-slot heuristics. For example G[1] is a global flag even
        // when no object has been selected, or an object has child slot 31.
        self.is_global_indexed_list_chain(elm)
    }

    fn dispatch_global_indexed_list_property_direct(&mut self, elm: &[i32]) -> Result<bool> {
        if !self.global_indexed_list_must_dispatch_direct(elm) {
            return Ok(false);
        }
        let form_id = elm[0] as u32;
        self.ctx.vm_call = Some(runtime::VmCallMeta {
            element: elm.to_vec(),
            al_id: 0,
            ret_form: self.cfg.fm_int as i64,
        });
        if !runtime::dispatch_form_code(&mut self.ctx, form_id, &[])? {
            self.ctx.vm_call = None;
            bail!("unhandled global indexed-list property chain {:?}", elm);
        }
        self.ctx.vm_call = None;
        if let Some(v) = self.ctx.pop() {
            self.push_return_value_raw(v);
        } else {
            bail!("global indexed-list property returned no value: {:?}", elm);
        }
        Ok(true)
    }

    fn dispatch_global_indexed_list_assign_direct(
        &mut self,
        elm: &[i32],
        al_id: i32,
        rhs: Value,
    ) -> Result<bool> {
        if !self.global_indexed_list_must_dispatch_direct(elm) {
            return Ok(false);
        }
        let form_id = elm[0] as u32;
        let args: Vec<Value> = vec![rhs];
        self.ctx.vm_call = Some(runtime::VmCallMeta {
            element: elm.to_vec(),
            al_id: al_id as i64,
            ret_form: 0,
        });
        if !runtime::dispatch_form_code(&mut self.ctx, form_id, &args)? {
            self.ctx.vm_call = None;
            bail!("unhandled global indexed-list assignment chain {:?}", elm);
        }
        self.ctx.vm_call = None;
        self.ctx.stack.clear();
        self.drain_pending_frame_action_finishes()?;
        Ok(true)
    }

    fn dispatch_global_indexed_list_command_direct(
        &mut self,
        elm: &[i32],
        al_id: i32,
        ret_form: i32,
        args: &mut Vec<Value>,
    ) -> Result<bool> {
        if !self.global_indexed_list_must_dispatch_direct(elm) {
            return Ok(false);
        }
        let form_id = elm[0] as u32;
        self.ctx.vm_call = Some(runtime::VmCallMeta {
            element: elm.to_vec(),
            al_id: al_id as i64,
            ret_form: ret_form as i64,
        });
        if !runtime::dispatch_form_code(&mut self.ctx, form_id, args)? {
            self.ctx.vm_call = None;
            bail!("unhandled global indexed-list command chain {:?}", elm);
        }
        self.ctx.vm_call = None;
        self.drain_pending_frame_action_finishes()?;
        if ret_form != self.cfg.fm_void {
            self.take_ctx_return(ret_form)?;
        } else {
            self.ctx.stack.clear();
        }
        Ok(true)
    }

    fn try_parent_slot_property(&mut self, elm: &[i32]) -> bool {
        if elm.len() != 3 || elm[1] != self.ctx.ids.elm_array || elm[2] <= 0 {
            return false;
        }
        // Siglus object-child shorthand reuses the same compact `[slot, ELM_ARRAY, parent]`
        // shape as generic parent-slot access. When we are already inside an object chain,
        // prefer the object child interpretation so title/menu patno updates like
        // `front.object[0].[29] = ...` continue to drive the actual child objects instead
        // of disappearing into the generic parent-form property bags.
        if self.ctx.globals.current_object_chain.is_some() && self.compact_object_op_allowed(elm[0])
        {
            return false;
        }
        let parent_form = elm[2] as u32;
        let slot = elm[0];
        let ret_form = self
            .ctx
            .vm_call
            .as_ref()
            .map(|m| m.ret_form)
            .unwrap_or(self.cfg.fm_int as i64);
        if ret_form == self.cfg.fm_str as i64 {
            let value = self
                .ctx
                .globals
                .str_props
                .get(&parent_form)
                .and_then(|m| m.get(&slot))
                .cloned()
                .unwrap_or_default();
            self.push_str(value);
        } else if let Some(value) = self
            .ctx
            .globals
            .str_props
            .get(&parent_form)
            .and_then(|m| m.get(&slot))
            .cloned()
        {
            self.push_str(value);
        } else {
            let value = self
                .ctx
                .globals
                .int_props
                .get(&parent_form)
                .and_then(|m| m.get(&slot).copied())
                .unwrap_or(0);
            self.push_int(value as i32);
        }
        true
    }

    fn compact_object_op_allowed(&self, op: i32) -> bool {
        op >= 0 && op <= 187
    }

    /// True when the chain head is a global form token instead of an object op.
    ///
    /// The original engine dispatches a command chain by its head token.  A
    /// chain that starts with a form id therefore belongs to that form, even
    /// when the remaining tokens happen to look like the compact object layout
    /// `[op, stage_no, ARRAY, obj_no, ...]` used by the heuristics below.
    ///
    /// EXCALL is the important case: `excall.stage[0].object[10].child[30].create(...)`
    /// compiles to `[EXCALL, ELM_EXCALL_STAGE, ARRAY, stage_idx, ELM_STAGE_OBJECT,
    /// ARRAY, obj_idx, ELM_OBJECT_CHILD, ARRAY, child_idx, op]`.  Without this
    /// guard the head (EXCALL) is mistaken for an object op and the chain is
    /// rewritten into a plain STAGE chain, so the EXCALL object is never
    /// created and the excall stage stays empty.
    fn chain_head_is_global_form(&self, head: i32) -> bool {
        if head < 0 {
            return false;
        }
        let head = head as u32;
        let ids = &self.ctx.ids;
        constants::matches_form_id(head, ids.form_global_excall, codes::FORM_GLOBAL_EXCALL)
            || constants::matches_form_id(head, ids.form_global_stage, codes::FORM_GLOBAL_STAGE)
            || constants::matches_form_id(head, ids.form_global_cgtable, codes::FORM_GLOBAL_CGTABLE)
    }

    fn compact_object_op_allowed_for_element(
        &self,
        elm: &[i32],
        allow_ambiguous_single_token_object_op: bool,
    ) -> bool {
        let Some(op) = elm.first().copied() else {
            return false;
        };
        if elm.len() == 1 && !allow_ambiguous_single_token_object_op {
            return false;
        }
        self.compact_object_op_allowed(op)
    }

    fn current_object_has_child_index(&self, child_idx: i32) -> bool {
        if self.current_object_chain_has_child_index(child_idx) {
            return true;
        }
        if child_idx < 0 {
            return false;
        }
        let Some((stage_idx, obj_idx)) = self.ctx.globals.current_stage_object else {
            return false;
        };
        let stage_form = self
            .ctx
            .globals
            .current_object_chain
            .as_ref()
            .and_then(|chain| chain.first().copied())
            .filter(|form| crate::runtime::forms::stage::is_stage_form_id(&self.ctx, *form))
            .map(|form| crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, form))
            .unwrap_or_else(|| crate::runtime::forms::stage::current_stage_form_id(&self.ctx));
        let Some(stage_state) = self.ctx.globals.stage_forms.get(&stage_form) else {
            return false;
        };
        let Some(list) = stage_state.object_lists.get(&stage_idx) else {
            return false;
        };
        let Some(obj) = list.get(obj_idx) else {
            return false;
        };
        (child_idx as usize) < obj.runtime.child_objects.len()
    }

    fn try_compact_object_chain(
        &self,
        elm: &[i32],
        allow_ambiguous_single_token_object_op: bool,
    ) -> Option<Vec<i32>> {
        if elm.is_empty() {
            return None;
        }

        // A chain that belongs to a global form must reach that form's
        // dispatcher; see chain_head_is_global_form().
        if self.chain_head_is_global_form(elm[0]) {
            return None;
        }

        let op = elm[0];
        if !self.compact_object_op_allowed_for_element(elm, allow_ambiguous_single_token_object_op)
        {
            return None;
        }

        let elm_array = if self.ctx.ids.elm_array != 0 {
            self.ctx.ids.elm_array
        } else {
            crate::runtime::forms::codes::ELM_ARRAY
        };
        let stage_object = if self.ctx.ids.stage_elm_object != 0 {
            self.ctx.ids.stage_elm_object
        } else {
            crate::runtime::forms::codes::STAGE_ELM_OBJECT
        };

        let looks_like_absolute_stage_alias_object = elm.len() >= 4
            && constants::is_stage_global_form(elm[0] as u32, self.ctx.ids.form_global_stage)
            && elm[1] == stage_object
            && (elm[2] == elm_array || elm[2] == crate::runtime::forms::codes::ELM_ARRAY);

        if looks_like_absolute_stage_alias_object {
            return None;
        }

        // Original command dispatch receives the complete element chain.  The
        // only compact form we keep for an ambient object context is the
        // explicit child shorthand used after an already-resolved OBJECT.  Do
        // not append arbitrary OBJECT op ids to current_object_chain here:
        // many unrelated forms share the same numeric element values.
        if let Some(prefix) = &self.ctx.globals.current_object_chain {
            if self.is_current_object_child_tail(elm) && self.current_object_has_child_index(elm[0])
            {
                let mut synthetic = prefix.clone();
                synthetic.push(crate::runtime::forms::codes::elm_value::OBJECT_CHILD);
                synthetic.push(elm_array);
                synthetic.push(elm[0]);
                if elm.len() > 2 {
                    if elm[2] == crate::runtime::forms::codes::elm_value::OBJECT_CHILD {
                        synthetic.extend_from_slice(&elm[3..]);
                    } else {
                        synthetic.extend_from_slice(&elm[2..]);
                    }
                }
                if Self::sg_mwnd_object_trace_enabled()
                    && (Self::sg_mwnd_chain_interesting(elm)
                        || Self::sg_mwnd_chain_interesting(&synthetic))
                {
                    eprintln!(
                        "[SG_DEBUG][MWND_OBJECT_TRACE][VM] try_compact child-shorthand elm={:?} prefix={:?} synthetic={:?}",
                        elm, prefix, synthetic
                    );
                }
                return Some(synthetic);
            }
        }

        // Explicit compact absolute form: [object_op, stage_no, ARRAY, obj_no, ...]
        // This still carries both the stage and object index, so it is not an
        // ambient-context guess.
        if elm.len() >= 4
            && elm[1] >= 0
            && (elm[2] == elm_array || elm[2] == crate::runtime::forms::codes::ELM_ARRAY)
            && elm[3] >= 0
        {
            let stage_idx = elm[1];
            if !(0..3).contains(&stage_idx) {
                return None;
            }
            let stage_form = crate::runtime::forms::stage::current_stage_form_id(&self.ctx) as i32;
            let mut synthetic = vec![
                stage_form,
                elm_array,
                stage_idx,
                stage_object,
                elm_array,
                elm[3],
                op,
            ];
            if elm.len() > 4 {
                synthetic.extend_from_slice(&elm[4..]);
            }
            if Self::sg_mwnd_object_trace_enabled()
                && (Self::sg_mwnd_chain_interesting(elm)
                    || Self::sg_mwnd_chain_interesting(&synthetic))
            {
                eprintln!(
                    "[SG_DEBUG][MWND_OBJECT_TRACE][VM] try_compact absolute elm={:?} synthetic={:?}",
                    elm, synthetic
                );
            }
            return Some(synthetic);
        }

        None
    }

    fn try_parent_slot_assign(&mut self, elm: &[i32], rhs: &Value) -> bool {
        if elm.len() != 3 || elm[1] != self.ctx.ids.elm_array || elm[2] <= 0 {
            return false;
        }
        // See try_parent_slot_property(): inside object chains this compact syntax is used for
        // object child operations, not generic parent-form slots.
        if self.ctx.globals.current_object_chain.is_some() && self.compact_object_op_allowed(elm[0])
        {
            return false;
        }
        let parent_form = elm[2] as u32;
        let slot = elm[0];
        match rhs {
            Value::Str(s) => {
                self.ctx
                    .globals
                    .str_props
                    .entry(parent_form)
                    .or_default()
                    .insert(slot, s.clone());
            }
            Value::Int(n) => {
                self.ctx
                    .globals
                    .int_props
                    .entry(parent_form)
                    .or_default()
                    .insert(slot, *n);
            }
            Value::NamedArg { value, .. } => return self.try_parent_slot_assign(elm, value),
            _ => return false,
        }
        true
    }

    fn exec_property(&mut self, mut elm: Vec<i32>) -> Result<()> {
        self.exec_property_slice(&mut elm)
    }

    fn exec_property_slice(&mut self, elm: &mut Vec<i32>) -> Result<()> {
        if crate::perf_flags::is_set("SG_TITLE_CHAIN_TRACE")
            && self.current_scene_name.as_deref() == Some("sys10_tt01")
            && matches!(elm.first().copied(), Some(83 | 84 | 24 | 25))
        {
            eprintln!(
                "[SG_TITLE_CHAIN_TRACE] line={} elm={:?} current_object_chain={:?} current_stage_object={:?}",
                self.current_line_no,
                elm,
                self.ctx.globals.current_object_chain,
                self.ctx.globals.current_stage_object
            );
        }
        if self.vm_trace_matches() {
            self.vm_trace(None, format_args!("exec_property enter elm={:?}", elm));
        }
        if elm.is_empty() {
            self.push_int(0);
            return Ok(());
        }
        // Call-local properties (declared by CD_DEC_PROP / populated by CD_ARG).
        if self.exec_call_property(&elm)? {
            self.vm_trace(
                None,
                format_args!("exec_property handled by call-property elm={:?}", elm),
            );
            return Ok(());
        }

        let head = elm[0];
        let head_owner = elm_code::owner(head);
        if head_owner == elm_code::ELM_OWNER_CALL_PROP {
            let current_idx = self
                .current_call_frame_index()
                .ok_or_else(|| anyhow!("call stack underflow"))?;
            let call_prop_id = elm_code::code(head) as i32;
            let prop_idx = self
                .find_call_prop_index_in_frame(current_idx, call_prop_id)
                .ok_or_else(|| {
                    anyhow!("missing direct CALL_PROP id={} for {:?}", call_prop_id, elm)
                })?;
            let prop = self.call_stack[current_idx].user_props[prop_idx].clone();
            if let Some(composed) = self.compose_call_prop_tail(&prop, &elm[1..]) {
                self.exec_property(composed)?;
                self.vm_trace(
                    None,
                    format_args!("exec_property direct CALL_PROP composed elm={:?}", elm),
                );
                return Ok(());
            }
            self.push_call_prop_result(&prop, &elm[1..], &elm)?;
            self.vm_trace(
                None,
                format_args!("exec_property direct CALL_PROP elm={:?}", elm),
            );
            return Ok(());
        }

        if head_owner == elm_code::ELM_OWNER_USER_PROP {
            let prop_id = elm_code::code(head);
            let cell = self
                .user_props
                .get(&prop_id)
                .cloned()
                .unwrap_or_else(|| self.default_user_prop_cell(prop_id));
            let array_idx = self.extract_array_index(&elm);
            self.trace_cf_condition_user_prop_read(
                self.stream.get_prg_cntr(),
                prop_id,
                array_idx,
                &cell,
                &elm,
            );
            self.push_user_prop_cell_result(&cell, &elm[1..], &elm)?;
            self.vm_trace(
                None,
                format_args!("exec_property direct USER_PROP elm={:?}", elm),
            );
            return Ok(());
        }

        if head_owner != elm_code::ELM_OWNER_FORM {
            bail!(
                "unsupported property owner {} for element {:?}",
                head_owner,
                elm
            );
        }

        if self.dispatch_global_indexed_list_property_direct(&elm)? {
            if self.vm_trace_matches() {
                self.vm_trace(
                    None,
                    format_args!("exec_property handled by global indexed-list elm={:?}", elm),
                );
            }
            return Ok(());
        }

        if self.try_parent_slot_property(&elm) {
            self.vm_trace(
                None,
                format_args!("exec_property handled by parent-slot elm={:?}", elm),
            );
            return Ok(());
        }
        if let Some(synthetic) = self.try_compact_object_chain(&elm, false) {
            self.vm_trace(
                None,
                format_args!(
                    "exec_property compact-object elm={:?} synthetic={:?}",
                    elm, synthetic
                ),
            );
            self.ctx.vm_call = Some(runtime::VmCallMeta {
                element: synthetic.clone(),
                al_id: 0,
                ret_form: self.cfg.fm_int as i64,
            });
            let form_id = self.canonical_runtime_form_id(synthetic[0] as u32);
            if !runtime::dispatch_form_code(&mut self.ctx, form_id, &[])? {
                self.ctx.vm_call = None;
                bail!(
                    "unhandled compact object property chain {:?} -> {:?}",
                    elm,
                    synthetic
                );
            }
            self.ctx.vm_call = None;
            self.update_compact_context_from_object_dispatch_chain(&synthetic);
            if let Some(v) = self.ctx.pop() {
                self.push_return_value_raw(v);
            } else {
                bail!("compact object property chain returned no value: {:?}", elm);
            }
            return Ok(());
        }

        let form_id = self.canonical_runtime_form_id(head as u32);
        let args: Vec<Value> = Vec::new();
        self.ctx.vm_call = Some(runtime::VmCallMeta {
            element: elm.clone(),
            al_id: 0,
            ret_form: self.cfg.fm_int as i64,
        });

        self.vm_trace(
            None,
            format_args!("exec_property dispatch form_id={} elm={:?}", form_id, elm),
        );
        if !runtime::dispatch_form_code(&mut self.ctx, form_id, &args)? {
            self.ctx.vm_call = None;
            bail!("unhandled form property chain {:?}", elm);
        }

        self.ctx.vm_call = None;
        if let Some(v) = self.ctx.pop() {
            self.push_return_value_raw(v);
        } else {
            bail!("property chain returned no value: {:?}", elm);
        }

        Ok(())
    }

    fn exec_assign(&mut self, elm: Vec<i32>, al_id: i32, rhs: Value) -> Result<()> {
        if elm.is_empty() {
            return Ok(());
        }

        self.trace_cgm_coord_assign(&elm, &rhs);

        // Call-local property assignment.
        if self.exec_call_assign(&elm, al_id, rhs.clone())? {
            return Ok(());
        }

        let head = elm[0];
        let head_owner = elm_code::owner(head);
        if head_owner == elm_code::ELM_OWNER_CALL_PROP {
            let current_idx = self
                .current_call_frame_index()
                .ok_or_else(|| anyhow!("call stack underflow"))?;
            let call_prop_id = elm_code::code(head) as i32;
            let prop_idx = self
                .find_call_prop_index_in_frame(current_idx, call_prop_id)
                .ok_or_else(|| {
                    anyhow!(
                        "missing direct CALL_PROP assign id={} for {:?}",
                        call_prop_id,
                        elm
                    )
                })?;
            let prop_for_compose = self.call_stack[current_idx].user_props[prop_idx].clone();
            if let Some(composed) = self.compose_call_prop_tail(&prop_for_compose, &elm[1..]) {
                self.exec_assign(composed, al_id, rhs)?;
                return Ok(());
            }
            let frame = self
                .call_stack
                .get_mut(current_idx)
                .ok_or_else(|| anyhow!("call stack underflow"))?;
            let prop = frame.user_props.get_mut(prop_idx).ok_or_else(|| {
                anyhow!("missing direct CALL_PROP slot assign id={}", call_prop_id)
            })?;
            Self::assign_call_prop_result(prop, &elm[1..], rhs)?;
            return Ok(());
        }

        if head_owner == elm_code::ELM_OWNER_USER_PROP {
            let prop_id = elm_code::code(head);
            if elm.len() >= 3 && self.call_array_marker(elm[1]) && elm[2] < 0 {
                return Ok(());
            }
            let array_idx = self.extract_array_index(&elm);
            let old_cell = self.user_props.get(&prop_id).cloned();
            self.assign_user_prop(prop_id, array_idx, rhs.clone());
            let new_cell = self.user_props.get(&prop_id);
            self.trace_cf_condition_user_prop_assign(
                self.stream.get_prg_cntr(),
                prop_id,
                array_idx,
                old_cell.as_ref(),
                new_cell,
                &rhs,
                &elm,
            );
            return Ok(());
        }

        if head_owner != elm_code::ELM_OWNER_FORM {
            bail!(
                "unsupported assignment owner {} for element {:?}",
                head_owner,
                elm
            );
        }

        if self.dispatch_global_indexed_list_assign_direct(&elm, al_id, rhs.clone())? {
            return Ok(());
        }

        if self.try_parent_slot_assign(&elm, &rhs) {
            return Ok(());
        }
        if let Some(synthetic) = self.try_compact_object_chain(&elm, true) {
            self.vm_trace(
                None,
                format_args!(
                    "exec_assign compact-object elm={:?} synthetic={:?} al_id={} rhs={:?}",
                    elm, synthetic, al_id, rhs
                ),
            );
            let args: Vec<Value> = vec![rhs];
            self.ctx.vm_call = Some(runtime::VmCallMeta {
                element: synthetic.clone(),
                al_id: al_id as i64,
                ret_form: 0,
            });
            let form_id = self.canonical_runtime_form_id(synthetic[0] as u32);
            if !runtime::dispatch_form_code(&mut self.ctx, form_id, &args)? {
                self.ctx.vm_call = None;
                bail!(
                    "unhandled compact object assignment chain {:?} -> {:?}",
                    elm,
                    synthetic
                );
            }
            self.ctx.vm_call = None;
            self.update_compact_context_from_object_dispatch_chain(&synthetic);
            self.ctx.stack.clear();
            self.drain_pending_frame_action_finishes()?;
            return Ok(());
        }

        let form_id = self.canonical_runtime_form_id(head as u32);
        self.vm_trace(
            None,
            format_args!(
                "exec_assign dispatch form_id={} elm={:?} al_id={} rhs={:?}",
                form_id, elm, al_id, rhs
            ),
        );
        let args: Vec<Value> = vec![rhs];
        if (crate::perf_flags::is_set("SIGLUS_TRACE_VM_COMMANDS")) {
            eprintln!(
                "[vm form assign] form={} al_id={} elm={:?} rhs={:?}",
                form_id,
                al_id,
                elm,
                args.first()
            );
        }
        self.ctx.vm_call = Some(runtime::VmCallMeta {
            element: elm.clone(),
            al_id: al_id as i64,
            ret_form: 0,
        });

        if !runtime::dispatch_form_code(&mut self.ctx, form_id, &args)? {
            self.ctx.vm_call = None;
            bail!("unhandled form assignment chain {:?}", elm);
        }
        self.ctx.vm_call = None;
        self.ctx.stack.clear();
        self.drain_pending_frame_action_finishes()?;
        Ok(())
    }

    fn dispatch_owner_command(
        &mut self,
        owner: u8,
        raw_head: i32,
        ret_form: i32,
        args: &[Value],
    ) -> Result<bool> {
        let cmd_no = elm_code::code(raw_head) as usize;

        if owner == elm_code::ELM_OWNER_CALL_CMD {
            // The original headers describe ELM_OWNER_CALL_CMD as a call command
            // that does not exist, and cmd_global.cpp does not dispatch it. Do not
            // reinterpret malformed bytecode as a command name and guess BG/CHR/
            // FADE behavior.
            let name = self
                .call_cmd_names
                .get(&(cmd_no as u32))
                .map(String::as_str)
                .unwrap_or("<unknown>");
            bail!(
                "invalid CALL_CMD owner: raw_head={} cmd_no={} name={}",
                raw_head,
                cmd_no,
                name
            );
        }

        if owner != elm_code::ELM_OWNER_USER_CMD {
            return Ok(false);
        }

        // C++ tnm_command_proc_user_cmd() passes the encoded user-command ID to
        // tnm_scene_proc_call_user_cmd(). C_tnm_scene_lexer::jump_to_user_cmd()
        // resolves pack-level include commands through Scene.pck.inc_cmds and
        // resolves only later IDs through the current scene's local command table.
        let requested_scene_no = self
            .current_scene_no
            .ok_or_else(|| anyhow!("USER_CMD executed without a current scene"))?;
        let command = self.resolve_user_command_by_id(requested_scene_no, cmd_no)?;
        self.vm_trace(
            None,
            format_args!(
                "USER_CMD decoded name={} target_scene={} offset=0x{:x} include={} ret_form={} args={:?}",
                command.name.as_str(),
                command.target_scene_no,
                command.target_offset,
                command.include_command,
                ret_form,
                args
            ),
        );
        self.sg_omv_trace(format!(
            "USER_CMD enter name={} raw_head={} cmd_no={} target_scene={} offset=0x{:x} include={} ret_form={} argc={} current_scene={:?} current_pc=0x{:x}",
            command.name.as_str(),
            raw_head,
            command.encoded_no,
            command.target_scene_no,
            command.target_offset,
            command.include_command,
            ret_form,
            args.len(),
            self.current_scene_no,
            self.stream.get_prg_cntr()
        ));
        self.enter_resolved_user_command(&command, ret_form, args, false, false)
    }

    fn command_consumes_read_flag_no(&self, elm: &[i32]) -> bool {
        fn global_consumes(op: i32) -> bool {
            matches!(
                op,
                crate::runtime::forms::codes::elm_value::GLOBAL_PRINT
                    | crate::runtime::forms::codes::elm_value::GLOBAL_SEL
                    | crate::runtime::forms::codes::elm_value::GLOBAL_SEL_CANCEL
                    | crate::runtime::forms::codes::elm_value::GLOBAL_SELMSG
                    | crate::runtime::forms::codes::elm_value::GLOBAL_SELMSG_CANCEL
                    | crate::runtime::forms::codes::elm_value::GLOBAL_SELBTN
                    | crate::runtime::forms::codes::elm_value::GLOBAL_SELBTN_CANCEL
                    | crate::runtime::forms::codes::elm_value::GLOBAL_SELBTN_START
                    | crate::runtime::forms::codes::elm_value::GLOBAL_KOE
                    | crate::runtime::forms::codes::elm_value::GLOBAL_KOE_PLAY_WAIT
                    | crate::runtime::forms::codes::elm_value::GLOBAL_KOE_PLAY_WAIT_KEY
            )
        }

        fn mwnd_consumes(op: i32) -> bool {
            matches!(
                op,
                crate::runtime::forms::codes::elm_value::MWND_PRINT
                    | crate::runtime::forms::codes::elm_value::MWND_SEL
                    | crate::runtime::forms::codes::elm_value::MWND_SEL_CANCEL
                    | crate::runtime::forms::codes::elm_value::MWND_SELMSG
                    | crate::runtime::forms::codes::elm_value::MWND_SELMSG_CANCEL
                    | crate::runtime::forms::codes::elm_value::MWND_KOE
                    | crate::runtime::forms::codes::elm_value::MWND_KOE_PLAY_WAIT
                    | crate::runtime::forms::codes::elm_value::MWND_KOE_PLAY_WAIT_KEY
            )
        }

        // C++ consumes the read-flag integer inside the concrete command
        // handler after CD_COMMAND has read the command metadata. The Rust VM
        // has to make the same decision from the actual element chain. Do not
        // assume the chain is exactly [FORM, OP]: commands can arrive through
        // object, mwnd, and global aliases, so scan every adjacent form/op pair.
        for pair in elm.windows(2) {
            let form_id = self.canonical_runtime_form_id(pair[0] as u32) as i32;
            let op = pair[1];
            if form_id == crate::runtime::forms::codes::FM_GLOBAL && global_consumes(op) {
                return true;
            }
            if form_id == crate::runtime::forms::codes::FM_MWND && mwnd_consumes(op) {
                return true;
            }
        }

        false
    }

    fn exec_command(
        &mut self,
        elm: Vec<i32>,
        al_id: i32,
        ret_form: i32,
        args: &mut Vec<Value>,
    ) -> Result<()> {
        let _perf = crate::perf_trace::Span::with_detail("vm.command", || {
            format!("elm={elm:?} al={al_id} args={args:?}")
        });
        if elm.is_empty() {
            self.push_default_for_ret(ret_form);
            return Ok(());
        }

        if self.exec_call_command(&elm, al_id, ret_form, args)? {
            return Ok(());
        }

        if elm.len() == 1 && self.exec_call_stack_control(elm[0], ret_form, args)? {
            return Ok(());
        }

        let raw_head = elm[0];
        let owner = elm_code::owner(raw_head);

        if owner == elm_code::ELM_OWNER_CALL_PROP {
            let current_idx = self
                .current_call_frame_index()
                .ok_or_else(|| anyhow!("call stack underflow"))?;
            let call_prop_id = elm_code::code(raw_head) as i32;
            let prop_idx = self
                .find_call_prop_index_in_frame(current_idx, call_prop_id)
                .ok_or_else(|| {
                    anyhow!(
                        "missing direct CALL_PROP command id={} for {:?}",
                        call_prop_id,
                        elm
                    )
                })?;
            let prop = self.call_stack[current_idx].user_props[prop_idx].clone();
            if let Some(composed) = self.compose_call_prop_tail(&prop, &elm[1..]) {
                self.exec_command(composed, al_id, ret_form, args)?;
                return Ok(());
            }
            self.push_default_for_ret(ret_form);
            return Ok(());
        }

        if owner == elm_code::ELM_OWNER_USER_PROP {
            let prop_id = elm_code::code(raw_head);
            if self.exec_user_prop_list_command(prop_id, &elm[1..], al_id, ret_form, args)? {
                return Ok(());
            }
            let cell = self
                .user_props
                .get(&prop_id)
                .cloned()
                .unwrap_or_else(|| self.default_user_prop_cell(prop_id));
            if let Some(composed) = self.compose_user_prop_tail(prop_id, &cell, &elm[1..]) {
                self.exec_command(composed, al_id, ret_form, args)?;
                return Ok(());
            }
            if cell.form == self.cfg.fm_str && elm.len() == 2 {
                self.call_prop_eval_str_op(&cell.str_value, elm[1], args, al_id)?;
                return Ok(());
            }
            self.push_default_for_ret(ret_form);
            return Ok(());
        }

        match owner {
            o if o == elm_code::ELM_OWNER_FORM => {
                // Suppress only the exact residual bare [GLOBAL.WIPE] command shape
                // observed at sys20_adv01 loop-increment sites. Real WIPE calls with
                // arguments still go through global.rs.
                if elm.len() == 1
                    && elm[0] == crate::runtime::forms::codes::elm_value::GLOBAL_WIPE
                    && args.is_empty()
                    && ret_form == self.cfg.fm_void
                {
                    self.vm_trace(
                        None,
                        "suppress bare residual GLOBAL.WIPE command".to_string(),
                    );
                    return Ok(());
                }

                if self.dispatch_global_indexed_list_command_direct(&elm, al_id, ret_form, args)? {
                    return Ok(());
                }
                if let Some(synthetic) = self.try_compact_object_chain(&elm, true) {
                    self.vm_trace(
                        None,
                        format_args!(
                            "exec_command compact-object elm={:?} synthetic={:?} al_id={} ret_form={} args={:?}",
                            elm, synthetic, al_id, ret_form, args
                        ),
                    );
                    if Self::sg_mwnd_object_trace_enabled()
                        && (Self::sg_mwnd_chain_interesting(&elm)
                            || Self::sg_mwnd_chain_interesting(&synthetic))
                    {
                        self.sg_mwnd_object_trace(format!(
                            "exec_command compact elm={:?} synthetic={:?} al_id={} ret_form={} args={:?} current_chain={:?} current_stage_object={:?}",
                            elm,
                            synthetic,
                            al_id,
                            ret_form,
                            args,
                            self.ctx.globals.current_object_chain,
                            self.ctx.globals.current_stage_object
                        ));
                    }
                    self.ctx.vm_call = Some(runtime::VmCallMeta {
                        element: synthetic.clone(),
                        al_id: al_id as i64,
                        ret_form: ret_form as i64,
                    });
                    let form_id = self.canonical_runtime_form_id(synthetic[0] as u32) as i32;
                    let op_id = if synthetic.len() >= 2 {
                        synthetic[1]
                    } else {
                        al_id
                    };
                    self.sg_omv_trace_command(
                        "compact", &synthetic, form_id, op_id, al_id, ret_form, args,
                    );
                    if !runtime::dispatch_form_code(&mut self.ctx, form_id as u32, args)? {
                        self.ctx.vm_call = None;
                        bail!(
                            "unhandled compact object command chain {:?} -> {:?}",
                            elm,
                            synthetic
                        );
                    }
                    self.ctx.vm_call = None;
                    self.update_compact_context_from_object_dispatch_chain(&synthetic);
                    self.drain_pending_frame_action_finishes()?;
                    if ret_form != self.cfg.fm_void {
                        if !self.ctx.stack.is_empty() {
                            self.take_ctx_return(ret_form)?;
                            return Ok(());
                        }
                        if self.ctx.wait_poll() {
                            if let Some(frame) = self.call_stack.last_mut() {
                                frame.delayed_ret_form = Some(ret_form);
                            } else {
                                self.delayed_ret_form = Some(ret_form);
                            }
                            return Ok(());
                        }
                    }
                    self.take_ctx_return(ret_form)?;
                    return Ok(());
                }

                let form_id = self.canonical_runtime_form_id(raw_head as u32) as i32;
                if self.exec_builtin_global_control(form_id, ret_form)? {
                    if ret_form != self.cfg.fm_void {
                        self.take_ctx_return(ret_form)?;
                    } else {
                        self.ctx.stack.clear();
                    }
                    return Ok(());
                }
                if self.exec_builtin_scene_form(&elm, form_id, al_id, ret_form, args)? {
                    return Ok(());
                }

                let op_id = if elm.len() >= 2 { elm[1] } else { al_id };
                self.ctx.vm_call = Some(runtime::VmCallMeta {
                    element: elm.clone(),
                    al_id: al_id as i64,
                    ret_form: ret_form as i64,
                });

                if (crate::perf_flags::is_set("SIGLUS_TRACE_VM_COMMANDS")) {
                    let elm_tail = elm
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let args_dbg = args
                        .iter()
                        .map(|v| format!("{v:?}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    eprintln!(
                        "[vm form cmd] form={} op={} argc={} ret_form={} al_id={} elm=[{}] args=[{}]",
                        form_id,
                        op_id,
                        args.len(),
                        ret_form,
                        al_id,
                        elm_tail,
                        args_dbg
                    );
                }

                self.sg_omv_trace_command("dispatch", &elm, form_id, op_id, al_id, ret_form, args);

                if !runtime::dispatch_form_code(&mut self.ctx, form_id as u32, args)? {
                    self.ctx.vm_call = None;
                    // Keep the VM alive on unhandled form chains: warn once per
                    // chain shape and push a default return so downstream
                    // take_ctx_return does not bail either. A hard failure here
                    // previously stopped the host tick loop entirely.
                    if self.unhandled_form_chains.insert(elm.clone()) {
                        eprintln!("[warn] unhandled form command chain {:?}, skipping", elm);
                        *self.unknown_forms.entry(form_id as i32).or_insert(0) += 1;
                    }
                    self.push_default_for_ret(ret_form);
                }
                self.ctx.vm_call = None;
                self.drain_pending_frame_action_finishes()?;
            }
            o if o == elm_code::ELM_OWNER_USER_CMD || o == elm_code::ELM_OWNER_CALL_CMD => {
                if (crate::perf_flags::is_set("SIGLUS_TRACE_VM_COMMANDS")) {
                    let cmd_no = elm_code::code(raw_head);
                    let elm_tail = elm
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let args_dbg = args
                        .iter()
                        .map(|v| format!("{v:?}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    eprintln!(
                        "[vm owner cmd] owner={} cmd_no={} argc={} ret_form={} al_id={} elm=[{}] args=[{}]",
                        owner,
                        cmd_no,
                        args.len(),
                        ret_form,
                        al_id,
                        elm_tail,
                        args_dbg
                    );
                }

                if !self.dispatch_owner_command(owner, raw_head, ret_form, args)? {
                    bail!("unhandled owner command chain {:?}", elm);
                }
                if owner == elm_code::ELM_OWNER_USER_CMD {
                    // USER_CMD has transferred control to the callee. Its return
                    // value will be materialized by CD_RETURN when that callee
                    // finishes, so CD_COMMAND must not consume ctx.stack now.
                    return Ok(());
                }
            }
            _ => {
                bail!("unsupported command owner {} for element {:?}", owner, elm);
            }
        }

        if ret_form != self.cfg.fm_void {
            if !self.ctx.stack.is_empty() {
                self.take_ctx_return(ret_form)?;
                return Ok(());
            }
            if self.ctx.wait_poll() {
                if let Some(frame) = self.call_stack.last_mut() {
                    frame.delayed_ret_form = Some(ret_form);
                } else {
                    self.delayed_ret_form = Some(ret_form);
                }
                return Ok(());
            }
        }

        self.take_ctx_return(ret_form)?;
        Ok(())
    }

    fn save_kind_to_original(kind: RuntimeSaveKind) -> Option<crate::original_save::SaveKind> {
        match kind {
            RuntimeSaveKind::Normal => Some(crate::original_save::SaveKind::Normal),
            RuntimeSaveKind::Quick => Some(crate::original_save::SaveKind::Quick),
            RuntimeSaveKind::End => Some(crate::original_save::SaveKind::End),
            RuntimeSaveKind::Inner => None,
        }
    }

    fn configured_runtime_save_count(&self, quick: bool) -> usize {
        let keys: [&str; 2] = if quick {
            ["#QUICK_SAVE.CNT", "QUICK_SAVE.CNT"]
        } else {
            ["#SAVE.CNT", "SAVE.CNT"]
        };
        let default_count = if quick { 3 } else { 10 };
        self.ctx
            .tables
            .gameexe
            .as_ref()
            .and_then(|cfg| keys.iter().find_map(|key| cfg.get_usize(*key)))
            .unwrap_or(default_count)
            .min(10000)
    }

    fn runtime_save_file_path(
        &self,
        kind: RuntimeSaveKind,
        index: usize,
    ) -> Option<std::path::PathBuf> {
        let save_kind = Self::save_kind_to_original(kind)?;
        let save_cnt = self.configured_runtime_save_count(false);
        let quick_cnt = self.configured_runtime_save_count(true);
        Some(crate::original_save::save_file_path_with_counts(
            &self.ctx.project_dir,
            save_cnt,
            quick_cnt,
            save_kind,
            index,
        ))
    }

    fn stamp_slot_with_local_time(slot: &mut crate::runtime::globals::SaveSlotState) {
        let now = crate::platform_time::local_time_fields();
        slot.exist = true;
        slot.year = now.year as i64;
        slot.month = now.month as i64;
        slot.day = now.day as i64;
        // SYSTEMTIME.wDayOfWeek uses 0..6 with Sunday = 0.
        slot.weekday = now.weekday_sunday0 as i64;
        slot.hour = now.hour as i64;
        slot.minute = now.minute as i64;
        slot.second = now.second as i64;
        slot.millisecond = now.millisecond as i64;
    }

    /// Build the slot record that ends up in the save file header and in the in-memory
    /// `save_slots` / `quick_save_slots` tables. Mirrors C++ `tnm_save_local_on_file`:
    /// timestamps come from `GetLocalTime` (i.e. "now"), while the textual fields
    /// (title / message / full_message / append_dir / append_name) come from the
    /// engine's m_local_save snapshot.
    ///
    /// Inner-save still pulls textual fields from live runtime state because the
    /// inner-save path here is the only consumer that doesn't go through SAVEPOINT.
    fn ensure_runtime_slot_for_save(
        &mut self,
        req: RuntimeSaveRequest,
    ) -> crate::runtime::globals::SaveSlotState {
        let mut slot = crate::runtime::globals::SaveSlotState::default();
        Self::stamp_slot_with_local_time(&mut slot);
        if let Some(snapshot) = self.ctx.local_save_snapshot.as_ref() {
            slot.title = snapshot.save_scene_title.clone();
            slot.message = snapshot.save_msg.clone();
            slot.full_message = if snapshot.save_full_msg.is_empty() {
                snapshot.save_msg.clone()
            } else {
                snapshot.save_full_msg.clone()
            };
            slot.append_dir = snapshot.append_dir.clone();
            slot.append_name = snapshot.append_name.clone();
        } else {
            // No snapshot exists (e.g. inner save before any SAVEPOINT). Fall back to
            // live runtime values so inner-save still records something meaningful.
            slot.title = self.ctx.globals.syscom.current_save_scene_title.clone();
            slot.message = self.ctx.globals.syscom.current_save_message.clone();
            slot.full_message = if self.ctx.globals.syscom.current_save_full_message.is_empty() {
                self.ctx.globals.syscom.current_save_message.clone()
            } else {
                self.ctx.globals.syscom.current_save_full_message.clone()
            };
            slot.append_dir = self.ctx.globals.append_dir.clone();
            slot.append_name = self.ctx.globals.append_name.clone();
        }

        match req.kind {
            RuntimeSaveKind::Normal => {
                if self.ctx.globals.syscom.save_slots.len() <= req.index {
                    self.ctx
                        .globals
                        .syscom
                        .save_slots
                        .resize_with(req.index + 1, Default::default);
                }
                self.ctx.globals.syscom.save_slots[req.index] = slot.clone();
            }
            RuntimeSaveKind::Quick => {
                if self.ctx.globals.syscom.quick_save_slots.len() <= req.index {
                    self.ctx
                        .globals
                        .syscom
                        .quick_save_slots
                        .resize_with(req.index + 1, Default::default);
                }
                self.ctx.globals.syscom.quick_save_slots[req.index] = slot.clone();
            }
            RuntimeSaveKind::End | RuntimeSaveKind::Inner => {}
        }
        slot
    }

    fn local_flag_count(&self) -> usize {
        if let Some(configured) = self.ctx.tables.gameexe.as_ref().and_then(|cfg| {
            cfg.get_usize("#FLAG.CNT")
                .or_else(|| cfg.get_usize("FLAG.CNT"))
        }) {
            return configured.min(10000);
        }

        [
            codes::ELM_GLOBAL_A,
            codes::ELM_GLOBAL_B,
            codes::ELM_GLOBAL_C,
            codes::ELM_GLOBAL_D,
            codes::ELM_GLOBAL_E,
            codes::ELM_GLOBAL_F,
            codes::ELM_GLOBAL_X,
        ]
        .into_iter()
        .map(|elm| self.int_list_by_element(elm).len())
        .chain(std::iter::once(
            self.str_list_by_element(codes::ELM_GLOBAL_S).len(),
        ))
        .max()
        .unwrap_or(1000)
        .max(1000)
        .min(10000)
    }

    fn mwnd_waku_btn_count(&self) -> usize {
        self.ctx
            .tables
            .gameexe
            .as_ref()
            .and_then(|cfg| {
                cfg.get_usize("#WAKU.BTN.CNT")
                    .or_else(|| cfg.get_usize("WAKU.BTN.CNT"))
            })
            .unwrap_or(8)
            .min(256)
    }

    fn int_list_by_element(&self, elm: i32) -> &[i64] {
        self.ctx
            .globals
            .int_lists
            .get(&(elm as u32))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn str_list_by_element(&self, elm: i32) -> &[String] {
        self.ctx
            .globals
            .str_lists
            .get(&(elm as u32))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn build_cpp_local_data_pod(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(356);
        let script = &self.ctx.globals.script;
        let syscom = &self.ctx.globals.syscom;
        let push_i32 = |out: &mut Vec<u8>, v: i64| out.extend_from_slice(&(v as i32).to_le_bytes());
        let push_bool = |out: &mut Vec<u8>, v: bool| out.push(if v { 1 } else { 0 });

        push_i32(&mut out, script.cur_koe_no);
        push_i32(&mut out, script.cur_chr_no);
        push_i32(&mut out, script.cur_read_flag_scn_no);
        push_i32(&mut out, script.cur_read_flag_flag_no);
        push_i32(&mut out, script.cursor_no);

        push_bool(&mut out, syscom.syscom_menu_disable);
        push_bool(&mut out, script.hide_mwnd_disable);
        push_bool(&mut out, script.msg_back_disable);
        push_bool(&mut out, script.shortcut_disable);

        push_bool(&mut out, script.skip_disable);
        push_bool(&mut out, script.ctrl_disable);
        push_bool(&mut out, script.not_stop_skip_by_click);
        push_bool(&mut out, script.not_skip_msg_by_click);
        push_bool(&mut out, script.skip_unread_message);
        push_bool(&mut out, script.auto_mode_flag);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        push_i32(&mut out, script.auto_mode_moji_wait);
        push_i32(&mut out, script.auto_mode_min_wait);
        push_i32(&mut out, script.auto_mode_moji_cnt);
        push_i32(&mut out, script.mouse_cursor_hide_onoff);
        push_i32(&mut out, script.mouse_cursor_hide_time);
        push_i32(&mut out, script.msg_back_save_cntr);

        push_i32(&mut out, script.msg_speed);
        push_bool(&mut out, script.msg_nowait);
        push_bool(&mut out, script.async_msg_mode);
        push_bool(&mut out, script.async_msg_mode_once);
        push_bool(&mut out, script.multi_msg_mode);
        push_bool(&mut out, script.skip_trigger);
        push_bool(&mut out, script.koe_dont_stop_on_flag);
        push_bool(&mut out, script.koe_dont_stop_off_flag);

        push_bool(&mut out, syscom.mwnd_btn_disable_all);
        push_bool(&mut out, syscom.mwnd_btn_touch_disable);
        push_bool(&mut out, script.mwnd_anime_on_flag);
        push_bool(&mut out, script.mwnd_anime_off_flag);
        push_bool(&mut out, script.mwnd_disp_off_flag);

        push_bool(&mut out, script.msg_back_off);
        push_bool(&mut out, script.msg_back_disp_off);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        push_i32(&mut out, script.font_bold);
        push_i32(&mut out, script.font_shadow);

        push_bool(&mut out, script.cursor_disp_off);
        push_bool(&mut out, script.cursor_move_by_key_disable);
        for key in 0u16..=255u16 {
            push_bool(&mut out, script.key_disable.contains(&(key as u8)));
        }

        push_bool(&mut out, script.quake_stop_flag);
        push_bool(&mut out, script.emote_mouth_stop_flag);
        push_bool(&mut out, self.ctx.globals.cg_table_off);
        push_bool(&mut out, script.bgmfade_flag);
        push_bool(&mut out, script.dont_set_save_point);
        push_bool(&mut out, script.ignore_r_flag);
        push_bool(&mut out, script.wait_display_vsync_off_flag);

        push_bool(&mut out, script.time_stop_flag);
        push_bool(&mut out, script.counter_time_stop_flag);
        push_bool(&mut out, script.frame_action_time_stop_flag);
        push_bool(&mut out, script.stage_time_stop_flag);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        debug_assert_eq!(out.len(), 356);
        out
    }

    /// Prefer the established layouts before probing the 360-byte variant.
    /// The following stack and menu records must line up at the chosen offset.
    fn detect_local_pod_size(rd: &crate::original_save::OriginalStreamReader<'_>) -> Option<usize> {
        const CANDIDATES: [usize; 7] = [LOCAL_POD_LAYOUT_SIZE, 340, 344, 348, 352, 332, 336];
        // The menu toggles alone can look valid four bytes early. Check all
        // seven absolute flag boundaries before falling back to inline arrays.
        if let Some(size) = CANDIDATES.into_iter().chain([360])
            .find(|&size| rd.check_local_layout(true, size).is_ok())
        {
            return Some(size);
        }
        for size in CANDIDATES {
            let mut probe = rd.clone();
            if probe.skip(size).is_err() {
                continue;
            }
            if Self::validate_local_tail(&mut probe).is_ok() {
                return Some(size);
            }
        }
        None
    }

    /// Structural sanity check for the fields that follow the local POD.
    ///
    /// Every stack count must be small, and the system-command menu is a run of
    /// 0/1 toggle bytes whose `exists`/`enable` pairs are almost always set. A
    /// wrong POD size lands inside raw POD bytes and fails one of these checks
    /// long before the reader reaches the end of the stream.
    fn validate_local_tail(rd: &mut crate::original_save::OriginalStreamReader<'_>) -> Result<()> {
        let int_cnt = rd.i32()?;
        anyhow::ensure!((0..=65536).contains(&int_cnt), "implausible int stack size");
        rd.skip(int_cnt as usize * 4)?;

        let str_cnt = rd.i32()?;
        anyhow::ensure!(
            (0..=65536).contains(&str_cnt),
            "implausible string stack size"
        );
        for _ in 0..str_cnt {
            let len = rd.i32()?;
            anyhow::ensure!(
                len == -1 || (0..=4096).contains(&len),
                "implausible stacked string length"
            );
            if len > 0 {
                rd.skip(len as usize * 2)?;
            }
        }

        let ep_cnt = rd.i32()?;
        anyhow::ensure!(
            (0..=65536).contains(&ep_cnt),
            "implausible element point count"
        );
        rd.skip(ep_cnt as usize * 4)?;
        rd.skip(12)?; // local real/game/wipe timers

        let mut toggles_on = 0usize;
        for _ in 0..15 {
            for _ in 0..2 {
                let b = rd.u8()?;
                anyhow::ensure!(b <= 1, "invalid system menu toggle byte");
                toggles_on += b as usize;
            }
        }
        anyhow::ensure!(toggles_on >= 20, "system menu toggles look unset");
        for _ in 0..4 {
            for _ in 0..3 {
                anyhow::ensure!(rd.u8()? <= 1, "invalid local extra switch byte");
            }
            rd.skip(2)?;
        }
        for _ in 0..4 {
            for _ in 0..2 {
                anyhow::ensure!(rd.u8()? <= 1, "invalid local extra mode byte");
            }
            rd.skip(2)?;
            rd.skip(4)?;
        }

        let fog_len = rd.i32()?;
        anyhow::ensure!(
            fog_len == -1 || (0..=4096).contains(&fog_len),
            "implausible fog texture name length"
        );
        if fog_len > 0 {
            rd.skip(fog_len as usize * 2)?;
        }
        Ok(())
    }

    fn read_cpp_local_data_pod(
        &mut self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<()> {
        // `C_tnm_local_data_pod` grew fields over the engine's lifetime, so the
        // raw POD size differs between builds (332/340/356 bytes are all in the
        // wild). Everything after the POD is self-describing enough to pick the
        // right size, and a wrong size makes the tail reader run off the end.
        let pod_start = rd.position();
        let pod_size = Self::detect_local_pod_size(rd).unwrap_or(LOCAL_POD_LAYOUT_SIZE);
        rd.extended_native = pod_size == 360;
        let detailed_layout = pod_size >= LOCAL_POD_LAYOUT_SIZE;
        let script = &mut self.ctx.globals.script;

        script.cur_koe_no = rd.i32()? as i64;
        script.cur_chr_no = rd.i32()? as i64;
        script.cur_read_flag_scn_no = rd.i32()? as i64;
        script.cur_read_flag_flag_no = rd.i32()? as i64;
        script.cursor_no = rd.i32()? as i64;

        if !detailed_layout {
            // Older builds place the remaining POD fields differently. Their
            // values are all presentation toggles (auto mode, cursor hiding,
            // disabled keys) that the resumed scene re-establishes, so keep the
            // runtime defaults instead of reading them from the wrong offsets.
            rd.seek(pod_start + pod_size)?;
            self.ctx.globals.syscom.replay_koe = if script.cur_koe_no >= 0 {
                Some((script.cur_koe_no, script.cur_chr_no))
            } else {
                None
            };
            return Ok(());
        }

        self.ctx.globals.syscom.syscom_menu_disable = rd.bool()?;
        script.hide_mwnd_disable = rd.bool()?;
        script.msg_back_disable = rd.bool()?;
        script.shortcut_disable = rd.bool()?;

        script.skip_disable = rd.bool()?;
        script.ctrl_disable = rd.bool()?;
        script.not_stop_skip_by_click = rd.bool()?;
        script.not_skip_msg_by_click = rd.bool()?;
        script.skip_unread_message = rd.bool()?;
        script.auto_mode_flag = rd.bool()?;
        rd.skip(2)?;
        script.auto_mode_moji_wait = rd.i32()? as i64;
        script.auto_mode_min_wait = rd.i32()? as i64;
        script.auto_mode_moji_cnt = rd.i32()? as i64;
        script.mouse_cursor_hide_onoff = rd.i32()? as i64;
        script.mouse_cursor_hide_time = rd.i32()? as i64;
        script.msg_back_save_cntr = rd.i32()? as i64;

        script.msg_speed = rd.i32()? as i64;
        script.msg_nowait = rd.bool()?;
        script.async_msg_mode = rd.bool()?;
        script.async_msg_mode_once = rd.bool()?;
        script.multi_msg_mode = rd.bool()?;
        script.skip_trigger = rd.bool()?;
        script.koe_dont_stop_on_flag = rd.bool()?;
        script.koe_dont_stop_off_flag = rd.bool()?;

        self.ctx.globals.syscom.mwnd_btn_disable_all = rd.bool()?;
        self.ctx.globals.syscom.mwnd_btn_touch_disable = rd.bool()?;
        script.mwnd_anime_on_flag = rd.bool()?;
        script.mwnd_anime_off_flag = rd.bool()?;
        script.mwnd_disp_off_flag = rd.bool()?;

        script.msg_back_off = rd.bool()?;
        script.msg_back_disp_off = rd.bool()?;
        rd.skip(2)?;
        script.font_bold = rd.i32()? as i64;
        script.font_shadow = rd.i32()? as i64;

        script.cursor_disp_off = rd.bool()?;
        script.cursor_runtime_visible = !script.cursor_disp_off;
        script.cursor_move_by_key_disable = rd.bool()?;
        script.key_disable.clear();
        for key in 0u16..=255u16 {
            if rd.bool()? {
                script.key_disable.insert(key as u8);
            }
        }

        script.quake_stop_flag = rd.bool()?;
        script.emote_mouth_stop_flag = rd.bool()?;
        if rd.extended_native {
            // The 360-byte settings record has a sentinel before the savepoint flags.
            rd.skip(4)?;
        }
        self.ctx.globals.cg_table_off = rd.bool()?;
        script.bgmfade_flag = rd.bool()?;
        script.dont_set_save_point = rd.bool()?;
        script.ignore_r_flag = rd.bool()?;
        script.wait_display_vsync_off_flag = rd.bool()?;

        script.time_stop_flag = rd.bool()?;
        script.counter_time_stop_flag = rd.bool()?;
        script.frame_action_time_stop_flag = rd.bool()?;
        script.stage_time_stop_flag = rd.bool()?;
        rd.skip(3)?;

        self.ctx.globals.syscom.replay_koe = if script.cur_koe_no >= 0 {
            Some((script.cur_koe_no, script.cur_chr_no))
        } else {
            None
        };
        Ok(())
    }

    fn write_cpp_syscom_menu(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        let base = w.position();
        let s = &self.ctx.globals.syscom;
        let push_ex =
            |w: &mut crate::original_save::OriginalStreamWriter, exist: bool, enable: bool| {
                w.push_bool(exist);
                w.push_bool(enable);
            };
        push_ex(w, s.read_skip.exist, s.read_skip.enable);
        push_ex(w, s.unread_skip.exist, s.unread_skip.enable);
        push_ex(w, s.auto_skip.exist, s.auto_skip.enable);
        push_ex(w, s.auto_mode.exist, s.auto_mode.enable);
        push_ex(w, s.hide_mwnd.exist, s.hide_mwnd.enable);
        push_ex(w, s.msg_back.exist, s.msg_back.enable);
        push_ex(w, s.save_feature.exist, s.save_feature.enable);
        push_ex(w, s.load_feature.exist, s.load_feature.enable);
        push_ex(w, s.return_to_sel.exist, s.return_to_sel.enable);
        push_ex(w, s.config_feature.exist, s.config_feature.enable);
        push_ex(w, s.manual_feature.exist, s.manual_feature.enable);
        push_ex(w, s.version_feature.exist, s.version_feature.enable);
        push_ex(w, s.return_to_menu.exist, s.return_to_menu.enable);
        push_ex(w, s.end_game.exist, s.end_game.enable);
        push_ex(w, s.cancel_feature.exist, s.cancel_feature.enable);
        for i in 0..4 {
            let sw = s.local_extra_switches.get(i).copied().unwrap_or(if i == 0 {
                s.local_extra_switch
            } else {
                runtime::globals::ToggleFeatureState::default()
            });
            w.push_bool(sw.exist);
            w.push_bool(sw.enable);
            w.push_bool(sw.onoff);
        }
        while (w.position() - base) % 4 != 0 {
            w.push_bool(false);
        }
        for i in 0..4 {
            let mode = s.local_extra_modes.get(i).copied().unwrap_or(if i == 0 {
                s.local_extra_mode
            } else {
                runtime::globals::ValueFeatureState::default()
            });
            w.push_bool(mode.exist);
            w.push_bool(mode.enable);
            w.push_padding(2);
            w.push_i32(mode.value as i32);
        }
        debug_assert_eq!(w.position() - base, 76);
    }

    fn read_cpp_syscom_menu(
        &mut self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<()> {
        fn read_ex(
            rd: &mut crate::original_save::OriginalStreamReader<'_>,
            state: &mut runtime::globals::ToggleFeatureState,
        ) -> Result<()> {
            state.exist = rd.bool()?;
            state.enable = rd.bool()?;
            Ok(())
        }

        let s = &mut self.ctx.globals.syscom;
        read_ex(rd, &mut s.read_skip)?;
        read_ex(rd, &mut s.unread_skip)?;
        read_ex(rd, &mut s.auto_skip)?;
        read_ex(rd, &mut s.auto_mode)?;
        read_ex(rd, &mut s.hide_mwnd)?;
        read_ex(rd, &mut s.msg_back)?;
        read_ex(rd, &mut s.save_feature)?;
        read_ex(rd, &mut s.load_feature)?;
        read_ex(rd, &mut s.return_to_sel)?;
        read_ex(rd, &mut s.config_feature)?;
        read_ex(rd, &mut s.manual_feature)?;
        read_ex(rd, &mut s.version_feature)?;
        read_ex(rd, &mut s.return_to_menu)?;
        read_ex(rd, &mut s.end_game)?;
        read_ex(rd, &mut s.cancel_feature)?;

        for sw in &mut s.local_extra_switches {
            sw.exist = rd.bool()?;
            sw.enable = rd.bool()?;
            sw.onoff = rd.bool()?;
        }
        rd.skip(2)?;
        for mode in &mut s.local_extra_modes {
            mode.exist = rd.bool()?;
            mode.enable = rd.bool()?;
            rd.skip(2)?;
            mode.value = rd.i32()? as i64;
        }
        s.local_extra_switch = s.local_extra_switches[0];
        s.local_extra_mode = s.local_extra_modes[0];
        Ok(())
    }

    fn write_empty_counter_param(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        w.push_bool(false);
        w.push_bool(false);
        w.push_bool(false);
        w.push_bool(false);
        w.push_i32(0);
        w.push_i32(0);
        w.push_i32(0);
        w.push_i32(0);
    }

    fn write_empty_frame_action(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        w.push_i32(0);
        w.push_str("");
        w.push_str("");
        w.push_i32(0);
        self.write_empty_counter_param(w);
    }

    fn write_empty_btn_select(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        w.push_i32(0);
        w.push_padding(112);
        w.push_bool(false);
        w.push_bool(false);
        w.push_bool(false);
        w.push_bool(false);
        w.push_bool(false);
        w.push_bool(false);
        w.push_str("");
        w.push_i32(0);
        w.push_i32(0);
    }

    fn write_empty_stage(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        w.push_empty_fixed_array();
        w.push_empty_fixed_array();
        w.push_empty_fixed_array();
        self.write_empty_btn_select(w);
        w.push_empty_fixed_array();
        w.push_empty_fixed_array();
        w.push_empty_fixed_array();
    }

    fn write_empty_screen(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        w.push_empty_fixed_array();
        w.push_padding(16);
        w.push_empty_fixed_array();
    }

    fn write_empty_sound(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        w.push_str("");
        w.push_i32(0);
        w.push_i32(0);
        w.push_bool(false);
        w.push_bool(false);
        w.push_i32(0);
        w.push_i32(0);
        w.push_empty_fixed_array();
        w.push_i32(0);
        w.push_str("");
    }

    fn write_empty_msg_back(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        w.push_i32(0);
        w.push_i32(0);
        w.push_i32(0);
        w.push_i32(0);
        w.push_bool(false);
    }

    fn write_cpp_prop(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        prop_id: i32,
        cell: &UserPropCell,
    ) {
        w.push_i32(prop_id);
        w.push_i32(cell.form);
        w.push_i32(cell.int_value);
        w.push_str(&cell.str_value);
        w.push_element(&cell.element);
        w.push_extend_items(&cell.list_items, |w, item| self.write_cpp_prop(w, 0, item));
        w.push_i32(cell.list_items.len() as i32);
        if cell.form == self.cfg.fm_intlist {
            let vals: Vec<i64> = cell.int_list.iter().map(|v| *v as i64).collect();
            w.push_extend_i32_list(&vals);
        } else if cell.form == self.cfg.fm_strlist {
            w.push_extend_str_list(&cell.str_list);
        }
    }

    fn read_cpp_prop(
        &self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<(i32, UserPropCell)> {
        let prop_id = rd.i32()?;
        let form = rd.i32()?;
        let int_value = rd.i32()?;
        let str_value = rd.string()?;
        let element = rd.element()?;
        let list_items = rd.extend_items(|rd| {
            let (_id, cell) = self.read_cpp_prop(rd)?;
            Ok(cell)
        })?;
        let _exp_cnt = rd.i32()?;
        let mut cell = UserPropCell::new(form, element);
        cell.int_value = int_value;
        cell.str_value = str_value;
        cell.list_items = list_items;
        if form == self.cfg.fm_intlist {
            cell.int_list = rd
                .extend_i32_list()?
                .into_iter()
                .map(|v| v as i32)
                .collect();
        } else if form == self.cfg.fm_strlist {
            cell.str_list = rd.extend_items(|rd| rd.string())?;
        }
        Ok((prop_id, cell))
    }

    fn write_cpp_inc_prop_list(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        let shared = self.shared_user_prop_count();
        let props: Vec<(i32, UserPropCell)> = (0..shared)
            .map(|idx| {
                let prop_id = idx as u16;
                let cell = self
                    .user_props
                    .get(&prop_id)
                    .cloned()
                    .unwrap_or_else(|| self.default_user_prop_cell(prop_id));
                (idx as i32, cell)
            })
            .collect();
        w.push_fixed_items(&props, |w, (id, cell)| self.write_cpp_prop(w, *id, cell));
    }

    fn read_cpp_inc_prop_list(
        &mut self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<()> {
        let props = rd.fixed_items(|rd| self.read_cpp_prop(rd))?;
        for (idx, (_stored_id, cell)) in props.into_iter().enumerate() {
            self.user_props.insert(idx as u16, cell);
        }
        Ok(())
    }

    fn write_cpp_current_scene_prop_lists(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
    ) {
        let shared = self.shared_user_prop_count();
        let declarations = |stream: &SceneStream<'_>| -> Vec<(i32, usize)> {
            let start = stream.header.scn_prop_list_ofs.max(0) as usize;
            (0..stream.header.scn_prop_cnt.max(0) as usize)
                .filter_map(|idx| {
                    let off = start.checked_add(idx.checked_mul(8)?)?;
                    let bytes = stream.chunk.get(off..off.checked_add(8)?)?;
                    let form = i32::from_le_bytes(bytes[..4].try_into().ok()?);
                    let size = i32::from_le_bytes(bytes[4..].try_into().ok()?).max(0) as usize;
                    Some((form, size))
                })
                .collect()
        };
        let records = |cells: &BTreeMap<u16, UserPropCell>, decls: &[(i32, usize)]| {
            let max_saved = cells
                .keys()
                .filter_map(|id| (*id as usize).checked_sub(shared))
                .max();
            let count = decls.len().max(max_saved.map_or(0, |idx| idx + 1));
            (0..count)
                .filter_map(|idx| {
                    let id = u16::try_from(shared.checked_add(idx)?).ok()?;
                    let cell = cells.get(&id).cloned().unwrap_or_else(|| {
                        let (form, size) = decls.get(idx).copied().unwrap_or((self.cfg.fm_list, 0));
                        self.default_user_prop_cell_with_decl(id, form, size)
                    });
                    Some((idx as i32, cell))
                })
                .collect::<Vec<_>>()
        };
        let mut scenes = Vec::new();
        if let Some(pck) = &self.scene_pck_cache {
            for (&scene_no, cells) in &self.scene_user_props {
                if Some(scene_no) == self.current_scene_no {
                    continue;
                }
                let Some(name) = pck.find_scene_name(scene_no) else {
                    continue;
                };
                let Ok((owner, range)) = pck.scn_data_shared(scene_no) else {
                    continue;
                };
                let Ok(stream) =
                    SceneStream::new_shared_range_with_string_codec(owner, range, pck.string_codec)
                else {
                    continue;
                };
                let props = records(cells, &declarations(&stream));
                if !props.is_empty() {
                    scenes.push((name.to_owned(), props));
                }
            }
        }
        let current = records(&self.user_props, &declarations(&self.stream));
        if !current.is_empty() {
            scenes.push((self.current_scene_name.clone().unwrap_or_default(), current));
        }
        w.push_i32(scenes.len() as i32);
        for (name, props) in scenes {
            w.push_str(&name);
            w.push_fixed_items(&props, |w, (id, cell)| self.write_cpp_prop(w, *id, cell));
        }
    }

    fn read_cpp_scene_prop_lists(
        &mut self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        current_scene_name: &str,
    ) -> Result<()> {
        let current_scene_no = self.ctx.lookup_scene_no(current_scene_name).ok();
        let shared = self.shared_user_prop_count();
        let scene_prop_cnt = rd.i32()?.max(0) as usize;
        for _ in 0..scene_prop_cnt {
            let scene_name = rd.string()?;
            let props = rd.fixed_items(|rd| self.read_cpp_prop(rd))?;
            if let Ok(scene_no) = self.ctx.lookup_scene_no(&scene_name) {
                self.restore_scene_prop_list(scene_no as usize, current_scene_no, shared, props)?;
            }
        }
        Ok(())
    }

    fn restore_scene_prop_list(
        &mut self,
        scene_no: usize,
        current_scene_no: Option<i64>,
        shared: usize,
        props: Vec<(i32, UserPropCell)>,
    ) -> Result<()> {
        if props.is_empty() {
            return Ok(());
        }
        let mut cells = BTreeMap::new();
        for (idx, (_, cell)) in props.into_iter().enumerate() {
            let id = u16::try_from(
                shared
                    .checked_add(idx)
                    .context("scene property index overflow")?,
            )
            .context("scene property index exceeds VM limit")?;
            cells.insert(id, cell);
        }
        if current_scene_no == i64::try_from(scene_no).ok() {
            self.user_props.extend(cells);
        } else {
            self.scene_user_props.insert(scene_no, cells);
        }
        Ok(())
    }

    fn write_cpp_call_prop(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        prop: &CallProp,
        scene_no: Option<usize>,
    ) {
        w.push_i32(scene_no.unwrap_or(0) as i32);
        w.push_i32(prop.prop_id);
        let mut cell = UserPropCell::new(prop.form, prop.element.clone());
        match &prop.value {
            CallPropValue::Int(v) => cell.int_value = *v,
            CallPropValue::Str(v) => cell.str_value = v.clone(),
            CallPropValue::Element(v) => cell.element = v.clone(),
            CallPropValue::IntList(v) => cell.int_list = v.clone(),
            CallPropValue::StrList(v) => cell.str_list = v.clone(),
        }
        self.write_cpp_prop(w, prop.prop_id, &cell);
    }

    fn read_cpp_call_prop(
        &self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<CallProp> {
        let _scn_no = rd.i32()?;
        let declared_prop_id = rd.i32()?;
        let (_stored_id, cell) = self.read_cpp_prop(rd)?;
        let value = if cell.form == self.cfg.fm_int {
            CallPropValue::Int(cell.int_value)
        } else if cell.form == self.cfg.fm_str {
            CallPropValue::Str(cell.str_value.clone())
        } else if cell.form == self.cfg.fm_intlist {
            CallPropValue::IntList(cell.int_list.clone())
        } else if cell.form == self.cfg.fm_strlist {
            CallPropValue::StrList(cell.str_list.clone())
        } else {
            CallPropValue::Element(cell.element.clone())
        };
        Ok(CallProp {
            prop_id: declared_prop_id,
            form: cell.form,
            decl_size: cell
                .int_list
                .len()
                .max(cell.str_list.len())
                .max(cell.list_items.len()),
            element: cell.element,
            value,
        })
    }

    fn write_cpp_call_frame(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        frame: &CallFrame,
    ) {
        let l: Vec<i64> = frame.int_args.iter().map(|v| *v as i64).collect();
        w.push_extend_i32_list(&l);
        w.push_extend_str_list(&frame.str_args);
        w.push_extend_items(&frame.user_props, |w, prop| {
            self.write_cpp_call_prop(w, prop, frame.return_scene_no)
        });
        let call_type = if frame.frame_action_proc {
            3
        } else if frame.return_pc != 0 {
            1
        } else {
            0
        };
        w.push_i32(call_type);
        w.push_i32(frame.ret_form);
        w.push_str(frame.return_scene_name.as_deref().unwrap_or(""));
        w.push_i32(frame.return_line_no);
        w.push_i32(frame.return_pc as i32);
    }

    fn flattened_call_stack_for_save(&self) -> Vec<CallFrame> {
        let mut frames = Vec::new();
        for saved in &self.scene_stack {
            let first_saved_frame = frames.len();
            for frame in &saved.call_stack {
                let mut frame = frame.clone();
                if frame.return_scene_name.is_none() {
                    frame.return_scene_no = saved.current_scene_no;
                    frame.return_scene_name = saved.current_scene_name.clone();
                    frame.return_line_no = saved.current_line_no;
                }
                frames.push(frame);
            }
            // Siglus stores the current lexer on the caller frame immediately
            // before every farcall (`tnm_save_call`). SceneExecFrame keeps that
            // lexer separately while the Rust VM is running, so fold it back
            // into the segment's top frame when writing the native call list.
            if frames.len() > first_saved_frame {
                let caller = frames.last_mut().expect("saved call segment is non-empty");
                caller.return_pc = saved.stream.get_prg_cntr();
                caller.return_scene_no = saved.current_scene_no;
                caller.return_scene_name = saved.current_scene_name.clone();
                caller.return_line_no = saved.current_line_no;
                caller.ret_form = saved.ret_form;
            }
        }
        // The active scene is the final owner in the flattened list. Its
        // frames must not accidentally retain the caller scene from the
        // moment a farcall constructed the new frame.
        for frame in &self.call_stack {
            let mut frame = frame.clone();
            frame.return_scene_no = self.current_scene_no;
            frame.return_scene_name = self.current_scene_name.clone();
            if frame.return_pc == 0 {
                frame.return_line_no = self.current_line_no;
            }
            frames.push(frame);
        }
        frames
    }

    fn read_cpp_call_frame(
        &self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<CallFrame> {
        let int_args: Vec<i32> = rd
            .extend_i32_list()?
            .into_iter()
            .map(|v| v as i32)
            .collect();
        let str_args: Vec<String> = rd.extend_items(|rd| rd.string())?;
        let user_props = rd.extend_items(|rd| self.read_cpp_call_prop(rd))?;
        let call_type = rd.i32()?;
        let ret_form = rd.i32()?;
        let scene_name = rd.string()?;
        let line_no = rd.i32()?;
        let return_pc = rd.i32()?.max(0) as usize;
        Ok(CallFrame {
            return_pc,
            return_scene_no: None,
            return_scene_name: (!scene_name.is_empty()).then_some(scene_name),
            return_line_no: line_no,
            ret_form,
            return_override: None,
            excall_proc: false,
            frame_action_proc: call_type == 3,
            arg_cnt: 0,
            delayed_ret_form: None,
            user_props,
            int_args,
            str_args,
        })
    }

    fn save_i32(v: i64) -> i32 {
        v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
    }

    fn write_cpp_counter_param(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        c: &runtime::globals::Counter,
    ) {
        let (
            is_running,
            real_flag,
            frame_mode,
            frame_loop_flag,
            frame_start_value,
            frame_end_value,
            frame_time,
            cur_time,
        ) = c.save_parts();
        w.push_bool(is_running);
        w.push_bool(real_flag);
        w.push_bool(frame_mode);
        w.push_bool(frame_loop_flag);
        w.push_i32(Self::save_i32(frame_start_value));
        w.push_i32(Self::save_i32(frame_end_value));
        w.push_i32(Self::save_i32(frame_time));
        w.push_i32(Self::save_i32(cur_time));
    }

    fn read_cpp_counter_param(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::Counter> {
        let is_running = rd.bool()?;
        let real_flag = rd.bool()?;
        let frame_mode = rd.bool()?;
        let frame_loop_flag = rd.bool()?;
        let frame_start_value = rd.i32()? as i64;
        let frame_end_value = rd.i32()? as i64;
        let frame_time = rd.i32()? as i64;
        let cur_time = rd.i32()? as i64;
        Ok(runtime::globals::Counter::from_save_parts(
            is_running,
            real_flag,
            frame_mode,
            frame_loop_flag,
            frame_start_value,
            frame_end_value,
            frame_time,
            cur_time,
        ))
    }

    fn write_cpp_value_prop(w: &mut crate::original_save::OriginalStreamWriter, value: &Value) {
        use crate::runtime::forms::codes;
        w.push_i32(0);
        match value {
            Value::Str(s) => {
                w.push_i32(codes::FM_STR);
                w.push_i32(0);
                w.push_str(s);
            }
            Value::Int(v) => {
                w.push_i32(codes::FM_INT);
                w.push_i32(Self::save_i32(*v));
                w.push_str("");
            }
            _ => {
                w.push_i32(codes::FM_INT);
                w.push_i32(0);
                w.push_str("");
            }
        }
        w.push_empty_element();
        w.push_i32(0);
        w.push_i32(0);
    }

    fn read_cpp_value_prop(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<Value> {
        use crate::runtime::forms::codes;
        let _id = rd.i32()?;
        let form = rd.i32()?;
        let int_value = rd.i32()?;
        let str_value = rd.string()?;
        let _element = rd.element()?;
        let _exp_list: Vec<Value> = rd.extend_items(|rd| Self::read_cpp_value_prop(rd))?;
        let _exp_cnt = rd.i32()?;
        if form == codes::FM_INTLIST {
            let _ = rd.extend_i32_list()?;
        } else if form == codes::FM_STRLIST {
            let _ = rd.extend_items(|rd| rd.string())?;
        }
        if form == codes::FM_STR {
            Ok(Value::Str(str_value))
        } else {
            Ok(Value::Int(int_value as i64))
        }
    }

    fn write_cpp_frame_action(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        fa: &runtime::globals::ObjectFrameActionState,
    ) {
        w.push_i32(Self::save_i32(fa.end_time));
        w.push_str(&fa.scn_name);
        w.push_str(&fa.cmd_name);
        w.push_extend_items(&fa.args, |w, arg| Self::write_cpp_value_prop(w, arg));
        self.write_cpp_counter_param(w, &fa.counter);
    }

    fn read_cpp_frame_action(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::ObjectFrameActionState> {
        let end_time = rd.i32()? as i64;
        let scn_name = rd.string()?;
        let cmd_name = rd.string()?;
        let args = rd.extend_items(|rd| Self::read_cpp_value_prop(rd))?;
        let counter = Self::read_cpp_counter_param(rd)?;
        Ok(runtime::globals::ObjectFrameActionState {
            scn_name,
            cmd_name,
            counter,
            end_time,
            real_time_flag: false,
            end_flag: false,
            args,
        })
    }

    fn write_cpp_int_event_raw(
        w: &mut crate::original_save::OriginalStreamWriter,
        e: &runtime::int_event::IntEvent,
    ) {
        w.push_i32s(&[
            e.def_value,
            e.value,
            e.cur_time,
            e.end_time,
            e.delay_time,
            e.start_value,
            e.cur_value,
            e.end_value,
            e.loop_type,
            e.speed_type,
            e.real_flag,
        ]);
    }

    fn read_cpp_int_event_raw(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::int_event::IntEvent> {
        let def_value = rd.i32()?;
        Ok(runtime::int_event::IntEvent {
            def_value,
            value: rd.i32()?,
            cur_time: rd.i32()?,
            end_time: rd.i32()?,
            delay_time: rd.i32()?,
            start_value: rd.i32()?,
            cur_value: rd.i32()?,
            end_value: rd.i32()?,
            loop_type: rd.i32()?,
            speed_type: rd.i32()?,
            real_flag: rd.i32()?,
        })
    }

    fn write_cpp_save_event(
        w: &mut crate::original_save::OriginalStreamWriter,
        e: &runtime::int_event::IntEvent,
    ) {
        if e.loop_type != -1 {
            w.push_i32(e.loop_type);
            Self::write_cpp_int_event_raw(w, e);
        } else {
            w.push_i32s(&[-1, e.value]);
        }
    }

    fn write_cpp_save_events<const N: usize>(
        w: &mut crate::original_save::OriginalStreamWriter,
        events: [&runtime::int_event::IntEvent; N],
    ) {
        // Idle objects dominate script savepoints. Pack their explicit native
        // pairs once per property group instead of extending the stream for
        // every property. Active groups retain the scalar format and order.
        let mut inactive = [[-1i32, 0]; N];
        let mut index = 0;
        while index < N {
            let event = events[index];
            if event.loop_type != -1 {
                for event in events {
                    Self::write_cpp_save_event(w, event);
                }
                return;
            }
            inactive[index][1] = event.value;
            index += 1;
        }
        w.push_i32s(bytemuck::cast_slice(&inactive));
    }

    fn read_cpp_save_event(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        def_value: i32,
    ) -> Result<runtime::int_event::IntEvent> {
        let loop_type = rd.i32()?;
        if loop_type != -1 {
            let mut e = Self::read_cpp_int_event_raw(rd)?;
            e.loop_type = loop_type;
            Ok(e)
        } else {
            let mut e = runtime::int_event::IntEvent::new(def_value);
            e.loop_type = -1;
            e.value = rd.i32()?;
            e.cur_value = e.value;
            Ok(e)
        }
    }

    fn write_cpp_int_event_extend_list(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        values: &[runtime::int_event::IntEvent],
    ) {
        w.push_extend_items(values, |w, e| Self::write_cpp_int_event_raw(w, e));
    }

    fn read_cpp_int_event_extend_list(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<Vec<runtime::int_event::IntEvent>> {
        rd.extend_items(|rd| Self::read_cpp_int_event_raw(rd))
    }

    fn write_cpp_group(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        g: &runtime::globals::GroupState,
    ) {
        w.push_i32(Self::save_i32(g.order));
        w.push_i32(Self::save_i32(g.layer));
        w.push_i32(Self::save_i32(g.cancel_priority));
        w.push_i32(Self::save_i32(g.cancel_se_no));
        w.push_i32(Self::save_i32(g.decided_button_no));
        w.push_i32(Self::save_i32(g.result));
        w.push_i32(Self::save_i32(g.result_button_no));
        w.push_bool(g.started);
        w.push_bool(g.pause_flag);
        w.push_bool(g.wait_flag);
        w.push_bool(g.cancel_flag);
        w.push_element(&g.target_object);
    }

    fn read_cpp_group(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::GroupState> {
        let mut g = runtime::globals::GroupState::default();
        g.order = rd.i32()? as i64;
        g.layer = rd.i32()? as i64;
        g.cancel_priority = rd.i32()? as i64;
        g.cancel_se_no = rd.i32()? as i64;
        g.decided_button_no = rd.i32()? as i64;
        if !rd.layout.is_indexed() {
            g.result = rd.i32()? as i64;
            g.result_button_no = rd.i32()? as i64;
        }
        g.started = rd.bool()?;
        g.pause_flag = rd.bool()?;
        g.wait_flag = rd.bool()?;
        g.cancel_flag = rd.bool()?;
        g.target_object = rd.element()?;
        Ok(g)
    }

    fn write_cpp_object(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        obj: &runtime::globals::ObjectState,
    ) {
        self.write_cpp_object_in_stage(w, obj, 1);
    }

    fn write_cpp_object_in_stage(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        obj: &runtime::globals::ObjectState,
        stage_idx: i64,
    ) {
        let b = &obj.base;
        let ev = &obj.runtime.prop_events;
        w.push_i32s(&[
            Self::save_i32(obj.object_type),
            Self::save_i32(b.wipe_copy),
            Self::save_i32(b.wipe_erase),
            Self::save_i32(b.click_disable),
        ]);
        // C_elm_object_param_filter: C_rect + C_argb.
        w.push_i32s(&[
            Self::save_i32(obj.rect_param.left),
            Self::save_i32(obj.rect_param.top),
            Self::save_i32(obj.rect_param.right),
            Self::save_i32(obj.rect_param.bottom),
            obj.rect_param.color_argb as i32,
        ]);
        // C_elm_object_param_string.
        w.push_i32s(&[
            Self::save_i32(obj.string_param.moji_size),
            Self::save_i32(obj.string_param.moji_space_x),
            Self::save_i32(obj.string_param.moji_space_y),
            Self::save_i32(obj.string_param.moji_cnt),
            Self::save_i32(obj.string_param.moji_color),
            Self::save_i32(obj.string_param.shadow_color),
            Self::save_i32(obj.string_param.fuchi_color),
            Self::save_i32(obj.string_param.shadow_mode),
        ]);
        // C_elm_object_param_number.
        w.push_i32s(&[
            Self::save_i32(obj.number_value),
            Self::save_i32(obj.number_param.keta_max),
            Self::save_i32(obj.number_param.disp_zero),
            Self::save_i32(obj.number_param.disp_sign),
            Self::save_i32(obj.number_param.tumeru_sign),
            Self::save_i32(obj.number_param.space_mod),
            Self::save_i32(obj.number_param.space),
        ]);
        if obj.object_type == 4 {
            // Native POD: 21 ints + bool + three bytes of alignment padding.
            let wp = &obj.weather_param;
            for v in [
                wp.weather_type,
                wp.cnt,
                wp.pat_mode,
                wp.pat_no_00,
                wp.pat_no_01,
                wp.pat_time,
                wp.move_time_x,
                wp.move_time_y,
                wp.sin_time_x,
                wp.sin_time_y,
                wp.sin_power_x,
                wp.sin_power_y,
                wp.center_x,
                wp.center_y,
                wp.center_rotate,
                wp.appear_range,
                wp.zoom_min,
                wp.zoom_max,
                wp.scale_x,
                wp.scale_y,
                wp.active_time,
            ] {
                w.push_i32(Self::save_i32(v));
            }
            w.push_bool(wp.real_time_flag);
            w.push_padding(3);
        }
        w.push_i32(Self::save_i32(obj.thumb_save_no));
        w.push_bool(obj.movie.loop_flag);
        w.push_bool(obj.movie.auto_free_flag);
        w.push_bool(obj.movie.real_time_flag);
        w.push_bool(obj.movie.pause_flag);
        if obj.object_type == 12 {
            w.push_i32(Self::save_i32(obj.emote.width));
            w.push_i32(Self::save_i32(obj.emote.height));
            for option in obj.emote.timeline_options {
                w.push_i32(Self::save_i32(option));
            }
            w.push_i32(Self::save_i32(obj.emote.koe_chara_no));
            w.push_i32(Self::save_i32(obj.emote.koe_mouth_volume));
            w.push_i32(Self::save_i32(obj.emote.rep_x));
            w.push_i32(Self::save_i32(obj.emote.rep_y));
        }
        if obj.button.enabled {
            w.push_i32(1);
            w.push_i32(Self::save_i32(obj.button.sys_type));
            w.push_i32(Self::save_i32(obj.button.sys_type_opt));
            w.push_i32(Self::save_i32(obj.button.action_no));
            w.push_i32(Self::save_i32(obj.button.se_no));
            w.push_i32(Self::save_i32(obj.button.button_no));
            w.push_element(&obj.button.saved_group_element());
            w.push_i32(if obj.button.push_keep { 1 } else { 0 });
            w.push_i32(Self::save_i32(obj.button.state));
            w.push_i32(Self::save_i32(obj.button.mode));
            w.push_i32(Self::save_i32(obj.button.cut_no));
            w.push_i32(-1);
            w.push_i32(-1);
            w.push_i32(Self::save_i32(obj.button.decided_action_z_no));
            w.push_i32(0);
            w.push_i32(if obj.button.alpha_test { 1 } else { 0 });
        } else {
            w.push_i32(0);
        }
        w.push_i32(Self::save_i32(b.disp));
        // Original saves obp.pat_no as a whole C_elm_int_event (raw 44-byte
        // struct), not a plain int. A plain int here shifted every following
        // field by 40 bytes for each object, which is what crashed the
        // original engine on our saves and corrupted our own stage restore.
        {
            let mut pat_ev = ev.patno.clone();
            if pat_ev.loop_type == -1 {
                pat_ev.def_value = b.patno as i32;
                pat_ev.value = b.patno as i32;
                pat_ev.cur_value = b.patno as i32;
            }
            Self::write_cpp_int_event_raw(w, &pat_ev);
        }
        w.push_i32s(&[
            Self::save_i32(b.order),
            Self::save_i32(b.layer),
            Self::save_i32(b.world),
            Self::save_i32(b.child_sort_type),
        ]);
        Self::write_cpp_save_events(
            w,
            [
                &ev.x,
                &ev.y,
                &ev.z,
                &ev.center_x,
                &ev.center_y,
                &ev.center_z,
                &ev.center_rep_x,
                &ev.center_rep_y,
                &ev.center_rep_z,
                &ev.scale_x,
                &ev.scale_y,
                &ev.scale_z,
                &ev.rotate_x,
                &ev.rotate_y,
                &ev.rotate_z,
            ],
        );
        w.push_i32(Self::save_i32(b.clip_use));
        Self::write_cpp_save_events(
            w,
            [&ev.clip_left, &ev.clip_top, &ev.clip_right, &ev.clip_bottom],
        );
        w.push_i32(Self::save_i32(b.src_clip_use));
        Self::write_cpp_save_events(
            w,
            [
                &ev.src_clip_left,
                &ev.src_clip_top,
                &ev.src_clip_right,
                &ev.src_clip_bottom,
                &ev.tr,
                &ev.mono,
                &ev.reverse,
                &ev.bright,
                &ev.dark,
                &ev.color_r,
                &ev.color_g,
                &ev.color_b,
                &ev.color_rate,
                &ev.color_add_r,
                &ev.color_add_g,
                &ev.color_add_b,
            ],
        );
        for v in [
            b.mask_no,
            b.tonecurve_no,
            b.light_no,
            b.fog_use,
            b.culling,
            b.alpha_test,
            b.alpha_blend,
            b.blend,
            0,
        ] {
            w.push_i32(Self::save_i32(v));
        }
        self.write_cpp_int_event_extend_list(w, &obj.runtime.prop_event_lists.x_rep);
        self.write_cpp_int_event_extend_list(w, &obj.runtime.prop_event_lists.y_rep);
        self.write_cpp_int_event_extend_list(w, &obj.runtime.prop_event_lists.z_rep);
        self.write_cpp_int_event_extend_list(w, &obj.runtime.prop_event_lists.tr_rep);
        w.push_extend_i32_list(&obj.runtime.prop_lists.f);
        w.push_str(obj.file_name.as_deref().unwrap_or(""));
        w.push_str(obj.string_value.as_deref().unwrap_or(""));
        w.push_str(&obj.button.decided_action_scn_name);
        w.push_str(&obj.button.decided_action_cmd_name);
        if obj.object_type == 12 {
            for timeline in &obj.emote.timeline_names {
                w.push_str(timeline);
            }
        }
        self.write_cpp_frame_action(w, &obj.frame_action);
        w.push_extend_items(&obj.frame_action_ch, |w, fa| {
            self.write_cpp_frame_action(w, fa)
        });
        obj.gan.write_save(w, obj.gan_file.as_deref());
        w.push_extend_items(&obj.runtime.child_objects, |w, child| {
            self.write_cpp_object_in_stage(w, child, stage_idx)
        });
    }

    fn read_cpp_object(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::ObjectState> {
        let mut obj = runtime::globals::ObjectState::default();
        obj.object_type = rd.i32()? as i64;
        obj.base.wipe_copy = rd.i32()? as i64;
        obj.base.wipe_erase = rd.i32()? as i64;
        obj.base.click_disable = rd.i32()? as i64;
        obj.rect_param.left = rd.i32()? as i64;
        obj.rect_param.top = rd.i32()? as i64;
        obj.rect_param.right = rd.i32()? as i64;
        obj.rect_param.bottom = rd.i32()? as i64;
        obj.rect_param.color_argb = rd.i32()? as u32;
        obj.string_param.moji_size = rd.i32()? as i64;
        obj.string_param.moji_space_x = rd.i32()? as i64;
        obj.string_param.moji_space_y = rd.i32()? as i64;
        obj.string_param.moji_cnt = rd.i32()? as i64;
        obj.string_param.moji_color = rd.i32()? as i64;
        obj.string_param.shadow_color = rd.i32()? as i64;
        obj.string_param.fuchi_color = rd.i32()? as i64;
        obj.string_param.shadow_mode = rd.i32()? as i64;
        obj.number_value = rd.i32()? as i64;
        obj.number_param.keta_max = rd.i32()? as i64;
        obj.number_param.disp_zero = rd.i32()? as i64;
        obj.number_param.disp_sign = rd.i32()? as i64;
        obj.number_param.tumeru_sign = rd.i32()? as i64;
        obj.number_param.space_mod = rd.i32()? as i64;
        obj.number_param.space = rd.i32()? as i64;
        if obj.object_type == 4 {
            obj.weather_param.weather_type = rd.i32()? as i64;
            obj.weather_param.cnt = rd.i32()? as i64;
            obj.weather_param.pat_mode = rd.i32()? as i64;
            obj.weather_param.pat_no_00 = rd.i32()? as i64;
            obj.weather_param.pat_no_01 = rd.i32()? as i64;
            obj.weather_param.pat_time = rd.i32()? as i64;
            obj.weather_param.move_time_x = rd.i32()? as i64;
            obj.weather_param.move_time_y = rd.i32()? as i64;
            obj.weather_param.sin_time_x = rd.i32()? as i64;
            obj.weather_param.sin_time_y = rd.i32()? as i64;
            obj.weather_param.sin_power_x = rd.i32()? as i64;
            obj.weather_param.sin_power_y = rd.i32()? as i64;
            obj.weather_param.center_x = rd.i32()? as i64;
            obj.weather_param.center_y = rd.i32()? as i64;
            obj.weather_param.center_rotate = rd.i32()? as i64;
            obj.weather_param.appear_range = rd.i32()? as i64;
            obj.weather_param.zoom_min = rd.i32()? as i64;
            obj.weather_param.zoom_max = rd.i32()? as i64;
            obj.weather_param.scale_x = rd.i32()? as i64;
            obj.weather_param.scale_y = rd.i32()? as i64;
            obj.weather_param.active_time = rd.i32()? as i64;
            obj.weather_param.real_time_flag = rd.bool()?;
            if !rd.legacy_object_layout {
                rd.skip(3)?;
            }
        }
        obj.thumb_save_no = rd.i32()? as i64;
        obj.movie.loop_flag = rd.bool()?;
        obj.movie.auto_free_flag = rd.bool()?;
        obj.movie.real_time_flag = rd.bool()?;
        obj.movie.pause_flag = rd.bool()?;
        if obj.object_type == 12 {
            obj.emote.width = rd.i32()? as i64;
            obj.emote.height = rd.i32()? as i64;
            for option in &mut obj.emote.timeline_options {
                *option = rd.i32()? as i64;
            }
            obj.emote.koe_chara_no = rd.i32()? as i64;
            obj.emote.koe_mouth_volume = rd.i32()? as i64;
            obj.emote.rep_x = rd.i32()? as i64;
            obj.emote.rep_y = rd.i32()? as i64;
        }
        let button_exist = rd.i32()? != 0;
        if button_exist {
            obj.button.enabled = true;
            obj.button.sys_type = rd.i32()? as i64;
            obj.button.sys_type_opt = rd.i32()? as i64;
            obj.button.action_no = rd.i32()? as i64;
            obj.button.se_no = rd.i32()? as i64;
            obj.button.button_no = rd.i32()? as i64;
            obj.button.restore_group_element(rd.element()?);
            obj.button.push_keep = rd.i32()? != 0;
            obj.button.state = rd.i32()? as i64;
            obj.button.mode = rd.i32()? as i64;
            obj.button.cut_no = rd.i32()? as i64;
            let _ = rd.i32()?;
            let _ = rd.i32()?;
            obj.button.decided_action_z_no = rd.i32()? as i64;
            let _ = rd.i32()?;
            obj.button.alpha_test = rd.i32()? != 0;
        }
        obj.base.disp = rd.i32()? as i64;
        // Mirror of the writer: original pat_no is a full C_elm_int_event.
        obj.runtime.prop_events.patno = Self::read_cpp_int_event_raw(rd)?;
        if obj.runtime.prop_events.patno.loop_type == -1 {
            obj.base.patno = obj.runtime.prop_events.patno.value as i64;
        }
        obj.base.order = rd.i32()? as i64;
        obj.base.layer = rd.i32()? as i64;
        obj.base.world = rd.i32()? as i64;
        obj.base.child_sort_type = rd.i32()? as i64;
        obj.runtime.prop_events.x = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.y = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.z = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.center_x = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.center_y = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.center_z = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.center_rep_x = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.center_rep_y = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.center_rep_z = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.scale_x = Self::read_cpp_save_event(rd, 1000)?;
        obj.runtime.prop_events.scale_y = Self::read_cpp_save_event(rd, 1000)?;
        obj.runtime.prop_events.scale_z = Self::read_cpp_save_event(rd, 1000)?;
        obj.runtime.prop_events.rotate_x = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.rotate_y = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.rotate_z = Self::read_cpp_save_event(rd, 0)?;
        obj.base.clip_use = rd.i32()? as i64;
        obj.runtime.prop_events.clip_left = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.clip_top = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.clip_right = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.clip_bottom = Self::read_cpp_save_event(rd, 0)?;
        obj.base.src_clip_use = rd.i32()? as i64;
        obj.runtime.prop_events.src_clip_left = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.src_clip_top = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.src_clip_right = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.src_clip_bottom = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.tr = Self::read_cpp_save_event(rd, 255)?;
        obj.runtime.prop_events.mono = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.reverse = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.bright = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.dark = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.color_r = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.color_g = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.color_b = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.color_rate = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.color_add_r = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.color_add_g = Self::read_cpp_save_event(rd, 0)?;
        obj.runtime.prop_events.color_add_b = Self::read_cpp_save_event(rd, 0)?;
        obj.base.mask_no = rd.i32()? as i64;
        obj.base.tonecurve_no = rd.i32()? as i64;
        obj.base.light_no = rd.i32()? as i64;
        obj.base.fog_use = rd.i32()? as i64;
        obj.base.culling = rd.i32()? as i64;
        obj.base.alpha_test = rd.i32()? as i64;
        obj.base.alpha_blend = rd.i32()? as i64;
        obj.base.blend = rd.i32()? as i64;
        let _flags = rd.i32()?;
        obj.runtime.prop_event_lists.x_rep = Self::read_cpp_int_event_extend_list(rd)?;
        obj.runtime.prop_event_lists.y_rep = Self::read_cpp_int_event_extend_list(rd)?;
        obj.runtime.prop_event_lists.z_rep = Self::read_cpp_int_event_extend_list(rd)?;
        obj.runtime.prop_event_lists.tr_rep = Self::read_cpp_int_event_extend_list(rd)?;
        obj.runtime.prop_lists.f = rd.extend_i32_list()?;
        let file_name = rd.string()?;
        obj.file_name = if file_name.is_empty() {
            None
        } else {
            Some(file_name)
        };
        let string_value = rd.string()?;
        obj.string_value = if string_value.is_empty() {
            None
        } else {
            Some(string_value)
        };
        obj.button.decided_action_scn_name = rd.string()?;
        obj.button.decided_action_cmd_name = rd.string()?;
        if obj.object_type == 12 {
            for timeline in &mut obj.emote.timeline_names {
                *timeline = rd.string()?;
            }
        }
        obj.frame_action = Self::read_cpp_frame_action(rd)?;
        obj.frame_action_ch = rd.extend_items(|rd| Self::read_cpp_frame_action(rd))?;
        obj.gan = runtime::gan::GanState::read_save(rd)?;
        let gan_file = obj.gan.name().to_owned();
        obj.gan_file = if gan_file.is_empty() {
            None
        } else {
            Some(gan_file)
        };
        obj.runtime.child_objects = rd.extend_items(|rd| Self::read_cpp_object(rd))?;
        obj.used = obj.object_type != 0
            || obj.file_name.is_some()
            || obj.string_value.is_some()
            || !obj.runtime.child_objects.is_empty()
            || obj.button.enabled
            || obj.gan_file.is_some();
        Ok(obj)
    }

    fn write_cpp_mwnd_glyph(
        w: &mut crate::original_save::OriginalStreamWriter,
        glyph: &runtime::globals::MwndGlyphState,
    ) {
        // C_tnm_moji is eight consecutive 32-bit integers.
        w.push_i32(glyph.moji_type);
        w.push_i32(glyph.code);
        w.push_i32(Self::save_i32(glyph.size));
        w.push_i32(Self::save_i32(glyph.moji_color_no));
        w.push_i32(Self::save_i32(glyph.shadow_color_no));
        w.push_i32(Self::save_i32(glyph.fuchi_color_no));
        w.push_i32(Self::save_i32(glyph.x));
        w.push_i32(Self::save_i32(glyph.y));
        w.push_bool(glyph.appeared);
        w.push_bool(glyph.ruby);
    }

    fn read_cpp_mwnd_glyph(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::MwndGlyphState> {
        let moji_type = rd.i32()?;
        let code = rd.i32()?;
        let size = rd.i32()? as i64;
        let moji_color_no = rd.i32()? as i64;
        let shadow_color_no = rd.i32()? as i64;
        let fuchi_color_no = rd.i32()? as i64;
        let x = rd.i32()? as i64;
        let y = rd.i32()? as i64;
        let appeared = rd.bool()?;
        let ruby = rd.bool()?;
        let ch = if moji_type == 0 {
            char::from_u32(code as u32).unwrap_or('\u{fffd}')
        } else {
            '\0'
        };
        Ok(runtime::globals::MwndGlyphState {
            moji_type,
            code,
            ch,
            x,
            y,
            size,
            moji_color_no,
            shadow_color_no,
            fuchi_color_no,
            shadow: shadow_color_no >= 0,
            fuchi: fuchi_color_no >= 0,
            bold: false,
            reveal_index: 1,
            ruby,
            appeared,
            message_button: None,
        })
    }

    fn active_mwnd_message_page(
        m: &runtime::globals::MwndState,
    ) -> runtime::globals::MwndMessagePageState {
        runtime::globals::MwndMessagePageState {
            msg_text: m.msg_text.clone(),
            glyphs: m.glyphs.clone(),
            disp_moji_cnt: m.disp_moji_cnt,
            hide_moji_cnt: m.hide_moji_cnt,
            cur_msg_type: m.cur_msg_type,
            cur_msg_type_decided: m.cur_msg_type_decided,
            ruby_start_pos: m.ruby_start_pos,
            ruby_start_ready: m.ruby_start_ready,
            cursor_pos: m.cursor_pos,
            moji_rep_pos: m.moji_rep_pos,
            indent_pos: m.indent_pos,
            indent_moji: m.indent_moji,
            indent_count: m.indent_count,
            line_head: m.line_head,
            ruby_pending: m.ruby_pending.clone(),
            moji_size: m.moji_size,
            moji_color: m.moji_color,
            shadow_color: m.shadow_color,
            fuchi_color: m.fuchi_color,
            chara_moji_color: m.chara_moji_color,
            chara_shadow_color: m.chara_shadow_color,
            chara_fuchi_color: m.chara_fuchi_color,
            msgbtn: m.msgbtn,
        }
    }

    fn write_cpp_mwnd_message(
        w: &mut crate::original_save::OriginalStreamWriter,
        m: &runtime::globals::MwndState,
        page: &runtime::globals::MwndMessagePageState,
    ) {
        // C_elm_mwnd_msg::PARAM (21 consecutive i32 fields).
        let (cnt_x, cnt_y) = m.window_moji_cnt.unwrap_or((0, 0));
        // C_elm_mwnd_msg::m_cur.moji_pos is the current text cursor, not
        // C_elm_mwnd::PARAM's message-area origin (saved separately).
        let (pos_x, pos_y) = page.cursor_pos;
        let (space_x, space_y) = m.moji_space.unwrap_or((-1, 10));
        let (talk_l, talk_t, talk_r, talk_b) = m.message_margin.unwrap_or((0, 0, 0, 0));
        for value in [
            cnt_x,
            cnt_y,
            pos_x,
            pos_y,
            page.moji_rep_pos.0,
            page.moji_rep_pos.1,
            page.moji_size.unwrap_or(m.default_moji_size),
            space_x,
            space_y,
            page.moji_color.unwrap_or(-1),
            page.shadow_color.unwrap_or(-1),
            page.fuchi_color.unwrap_or(-1),
            m.ruby_size,
            m.ruby_space,
            m.default_moji_size,
            0,
            m.name_bracket,
            talk_l,
            talk_t,
            talk_r,
            talk_b,
        ] {
            w.push_i32(Self::save_i32(value));
        }
        w.push_i32(Self::save_i32(page.chara_moji_color.unwrap_or(-1)));
        w.push_i32(Self::save_i32(page.chara_shadow_color.unwrap_or(-1)));
        w.push_i32(Self::save_i32(page.chara_fuchi_color.unwrap_or(-1)));
        w.push_i32(Self::save_i32(page.indent_pos));
        w.push_u16(page.indent_moji.unwrap_or('\0') as u32 as u16);
        w.push_i32(Self::save_i32(page.indent_count));
        w.push_i32(Self::save_i32(page.cur_msg_type));
        w.push_i32(Self::save_i32(page.ruby_start_pos.0));
        w.push_i32(Self::save_i32(page.ruby_start_pos.1));
        w.push_i32(Self::save_i32(page.disp_moji_cnt));
        w.push_i32(Self::save_i32(page.hide_moji_cnt));
        w.push_str(&page.msg_text);
        w.push_str(
            page.ruby_pending
                .as_ref()
                .map(|ruby| ruby.text.as_str())
                .unwrap_or(""),
        );
        let (btn_no, group_no, action_no, se_no) = page.msgbtn.unwrap_or((0, 0, 0, 0));
        w.push_i32(Self::save_i32(btn_no));
        w.push_i32(Self::save_i32(group_no));
        w.push_i32(Self::save_i32(action_no));
        w.push_i32(Self::save_i32(se_no));
        w.push_bool(page.cur_msg_type_decided);
        w.push_bool(page.line_head);
        w.push_bool(page.ruby_start_ready);
        w.push_bool(page.msgbtn.is_some());
        w.push_extend_items(&page.glyphs, |w, glyph| {
            Self::write_cpp_mwnd_glyph(w, glyph)
        });
    }

    fn read_cpp_mwnd_message(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        m: &mut runtime::globals::MwndState,
    ) -> Result<runtime::globals::MwndMessagePageState> {
        let cnt_x = rd.i32()? as i64;
        let cnt_y = rd.i32()? as i64;
        let pos_x = rd.i32()? as i64;
        let pos_y = rd.i32()? as i64;
        let rep_x = rd.i32()? as i64;
        let rep_y = rd.i32()? as i64;
        let moji_size = rd.i32()? as i64;
        let space_x = rd.i32()? as i64;
        let space_y = rd.i32()? as i64;
        let moji_color = rd.i32()? as i64;
        let shadow_color = rd.i32()? as i64;
        let fuchi_color = rd.i32()? as i64;
        let ruby_size = rd.i32()? as i64;
        let ruby_space = rd.i32()? as i64;
        let _name_moji_size = rd.i32()?;
        let _name_newline = rd.i32()?;
        let _name_bracket = rd.i32()?;
        let talk_l = rd.i32()? as i64;
        let talk_t = rd.i32()? as i64;
        let talk_r = rd.i32()? as i64;
        let talk_b = rd.i32()? as i64;
        m.window_moji_cnt = Some((cnt_x, cnt_y));
        m.moji_space = Some((space_x, space_y));
        m.message_margin = Some((talk_l, talk_t, talk_r, talk_b));
        m.ruby_size = ruby_size;
        m.ruby_space = ruby_space;

        let chara_moji = rd.i32()? as i64;
        let chara_shadow = rd.i32()? as i64;
        let chara_fuchi = rd.i32()? as i64;
        let indent_pos = rd.i32()? as i64;
        let indent_u16 = rd.u16()?;
        let indent_count = rd.i32()? as i64;
        let cur_msg_type = rd.i32()? as i64;
        let ruby_x = rd.i32()? as i64;
        let ruby_y = rd.i32()? as i64;
        let disp_moji_cnt = rd.i32()? as i64;
        let hide_moji_cnt = rd.i32()? as i64;
        let debug_msg = rd.string()?;
        let ruby = rd.string()?;
        let btn_no = rd.i32()? as i64;
        let group_no = rd.i32()? as i64;
        let action_no = rd.i32()? as i64;
        let se_no = rd.i32()? as i64;
        let cur_msg_type_decided = rd.bool()?;
        let line_head = rd.bool()?;
        let ruby_start_ready = rd.bool()?;
        let button_flag = rd.bool()?;
        let mut glyphs = rd.extend_items(Self::read_cpp_mwnd_glyph)?;
        let mut body_index = 0usize;
        for glyph in &mut glyphs {
            if !glyph.ruby {
                body_index += 1;
            }
            glyph.reveal_index = body_index.max(1);
            if button_flag {
                glyph.message_button = Some(runtime::globals::MwndMessageButtonState {
                    btn_no,
                    group_no,
                    action_no,
                    se_no,
                });
            }
        }
        let msg_text = if !debug_msg.is_empty() {
            debug_msg
        } else {
            let units: Vec<u16> = glyphs
                .iter()
                .filter(|glyph| glyph.moji_type == 0 && !glyph.ruby)
                .map(|glyph| glyph.code as u16)
                .collect();
            String::from_utf16_lossy(&units)
        };
        Ok(runtime::globals::MwndMessagePageState {
            msg_text,
            glyphs,
            disp_moji_cnt,
            hide_moji_cnt,
            cur_msg_type,
            cur_msg_type_decided,
            ruby_start_pos: (ruby_x, ruby_y),
            ruby_start_ready,
            cursor_pos: (pos_x, pos_y),
            moji_rep_pos: (rep_x, rep_y),
            indent_pos,
            indent_moji: (indent_u16 != 0)
                .then(|| char::from_u32(indent_u16 as u32).unwrap_or('\u{fffd}')),
            indent_count,
            line_head,
            ruby_pending: (!ruby.is_empty()).then_some(runtime::globals::MwndRubyPendingState {
                text: ruby,
                start_pos: Some((ruby_x, ruby_y)),
            }),
            moji_size: Some(moji_size),
            moji_color: (moji_color >= 0).then_some(moji_color),
            shadow_color: (shadow_color >= 0).then_some(shadow_color),
            fuchi_color: (fuchi_color >= 0).then_some(fuchi_color),
            chara_moji_color: (chara_moji >= 0).then_some(chara_moji),
            chara_shadow_color: (chara_shadow >= 0).then_some(chara_shadow),
            chara_fuchi_color: (chara_fuchi >= 0).then_some(chara_fuchi),
            msgbtn: button_flag.then_some((btn_no, group_no, action_no, se_no)),
        })
    }

    fn write_cpp_mwnd_waku(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        m: &runtime::globals::MwndState,
        name_waku: bool,
    ) {
        let template_no = if name_waku {
            // Preserve the engine's "no name frame" sentinel across saves.
            m.name_waku_no.unwrap_or(-1)
        } else {
            m.msg_waku_no.unwrap_or(0)
        };
        let waku_file: &str = if name_waku {
            &m.name_waku_file
        } else {
            &m.waku_file
        };
        let filter_file: &str = if name_waku {
            &m.name_filter_file
        } else {
            &m.filter_file
        };
        let margin = if name_waku {
            m.name_filter_margin.unwrap_or((0, 0, 0, 0))
        } else {
            m.filter_margin.unwrap_or((0, 0, 0, 0))
        };
        let (a, r, g, b) = if name_waku {
            m.name_filter_color.unwrap_or((0, 0, 0, 0))
        } else {
            m.filter_color.unwrap_or((0, 0, 0, 0))
        };
        let filter_config_color = if name_waku {
            m.name_filter_config_color
        } else {
            m.filter_config_color
        };
        let filter_config_tr = if name_waku {
            m.name_filter_config_tr
        } else {
            m.filter_config_tr
        };
        w.push_i32(Self::save_i32(template_no));
        w.push_str(waku_file);
        w.push_str(filter_file);
        for value in [margin.0, margin.1, margin.2, margin.3] {
            w.push_i32(Self::save_i32(value));
        }
        w.push_raw(&[b, g, r, a]);
        w.push_bool(filter_config_color);
        w.push_bool(filter_config_tr);
        // MSVC rounds STATE (22 bytes) up to four-byte alignment.
        w.push_padding(2);
        w.push_i32(Self::save_i32(template_no));
        w.push_i32(Self::save_i32(if name_waku { 0 } else { m.key_icon_mode }));
        let icon_pos = if name_waku { None } else { m.key_icon_pos };
        w.push_i32(Self::save_i32(icon_pos.map(|p| p.0).unwrap_or(0)));
        w.push_i32(Self::save_i32(icon_pos.map(|p| p.1).unwrap_or(0)));
        let faces: &[runtime::globals::ObjectState] = if name_waku { &[] } else { &m.face_list };
        let objects: &[runtime::globals::ObjectState] =
            if name_waku { &[] } else { &m.object_list };
        w.push_fixed_items(faces, |w, object| self.write_cpp_object(w, object));
        w.push_fixed_items(objects, |w, object| self.write_cpp_object(w, object));
    }

    fn read_cpp_mwnd_waku(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        m: &mut runtime::globals::MwndState,
        name_waku: bool,
    ) -> Result<()> {
        let template_no = rd.i32()? as i64;
        let waku_file = rd.string()?;
        let filter_file = rd.string()?;
        let margin = (
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
        );
        let color = rd.take_raw(4)?;
        let filter_config_color = rd.bool()?;
        let filter_config_tr = rd.bool()?;
        rd.skip(2)?;
        let _key_template = rd.i32()?;
        let key_mode = rd.i32()? as i64;
        let key_x = rd.i32()? as i64;
        let key_y = rd.i32()? as i64;
        let faces = rd.fixed_items(Self::read_cpp_object)?;
        let objects = rd.fixed_items(Self::read_cpp_object)?;
        if name_waku {
            // The name record is stored even when NAME_WAKU_NO is -1; keep the
            // engine's "no frame" sentinel instead of turning it into frame 0.
            m.name_waku_no = (template_no >= 0).then_some(template_no);
            m.name_waku_file = waku_file;
            m.name_filter_file = filter_file;
            m.name_filter_margin = Some(margin);
            m.name_filter_color = Some((color[3], color[2], color[1], color[0]));
            m.name_filter_config_color = filter_config_color;
            m.name_filter_config_tr = filter_config_tr;
        } else {
            m.msg_waku_no = Some(template_no);
            m.waku_file = waku_file;
            m.filter_file = filter_file;
            m.filter_margin = Some(margin);
            m.filter_color = Some((color[3], color[2], color[1], color[0]));
            m.filter_config_color = filter_config_color;
            m.filter_config_tr = filter_config_tr;
            m.key_icon_mode = key_mode;
            m.key_icon_pos = Some((key_x, key_y));
            m.face_list = faces;
            m.object_list = objects;
        }
        Ok(())
    }

    fn write_cpp_mwnd_name(
        w: &mut crate::original_save::OriginalStreamWriter,
        m: &runtime::globals::MwndState,
    ) {
        w.push_i32(0);
        let (space_x, space_y) = m.moji_space.unwrap_or((-1, 10));
        let (pos_x, pos_y) = m.name_message_pos;
        for value in [
            pos_x,
            pos_y,
            m.default_moji_size,
            space_x,
            space_y,
            m.name_text.chars().count() as i64,
            m.name_window_align,
            m.name_moji_color.unwrap_or(-1),
            m.name_shadow_color.unwrap_or(-1),
            m.name_fuchi_color.unwrap_or(-1),
        ] {
            w.push_i32(Self::save_i32(value));
        }
        w.push_str(&m.name_text);
        for value in [
            m.name_window_rect.0,
            m.name_window_rect.1,
            m.name_window_rect.2,
            m.name_window_rect.3,
        ] {
            w.push_i32(Self::save_i32(value));
        }
        w.push_extend_items(&m.name_glyphs, |w, glyph| {
            Self::write_cpp_mwnd_glyph(w, glyph)
        });
    }

    fn read_cpp_mwnd_name(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        m: &mut runtime::globals::MwndState,
    ) -> Result<()> {
        let _template_no = rd.i32()?;
        let pos_x = rd.i32()? as i64;
        let pos_y = rd.i32()? as i64;
        let _size = rd.i32()?;
        let _space_x = rd.i32()?;
        let _space_y = rd.i32()?;
        let _cnt = rd.i32()?;
        m.name_window_align = rd.i32()? as i64;
        let name_moji_color = rd.i32()? as i64;
        let name_shadow_color = rd.i32()? as i64;
        let name_fuchi_color = rd.i32()? as i64;
        m.name_moji_color = (name_moji_color >= 0).then_some(name_moji_color);
        m.name_shadow_color = (name_shadow_color >= 0).then_some(name_shadow_color);
        m.name_fuchi_color = (name_fuchi_color >= 0).then_some(name_fuchi_color);
        m.name_text = rd.string()?;
        m.name_message_pos = (pos_x, pos_y);
        // The name record stores text bounds. MWND already supplied the frame bounds.
        rd.skip(4 * std::mem::size_of::<i32>())?;
        m.name_glyphs = rd.extend_items(Self::read_cpp_mwnd_glyph)?;
        Ok(())
    }

    fn write_cpp_mwnd_selection(
        w: &mut crate::original_save::OriginalStreamWriter,
        m: &runtime::globals::MwndState,
    ) {
        w.push_i32(0);
        let (cnt_x, cnt_y) = m.window_moji_cnt.unwrap_or((0, 0));
        let (pos_x, pos_y) = m.message_pos.unwrap_or((0, 0));
        let (space_x, space_y) = m.moji_space.unwrap_or((-1, 10));
        for value in [
            cnt_x,
            cnt_y,
            pos_x,
            pos_y,
            m.default_moji_size,
            space_x,
            space_y,
            m.default_moji_color,
            m.default_shadow_color,
            m.default_fuchi_color,
        ] {
            w.push_i32(Self::save_i32(value));
        }
        let selection = m.selection.as_ref();
        w.push_i32(
            selection
                .map(|sel| sel.disp_item_count.min(i32::MAX as usize) as i32)
                .unwrap_or(0),
        );
        w.push_bool(selection.is_some_and(|sel| sel.cancel_enable));
        let choices: &[runtime::globals::MwndSelectionChoice] =
            selection.map(|sel| sel.choices.as_slice()).unwrap_or(&[]);
        w.push_u32(choices.len().min(u32::MAX as usize) as u32);
        for choice in choices {
            w.push_i32(Self::save_i32(choice.kind));
            w.push_i32(Self::save_i32(choice.pos.0));
            w.push_i32(Self::save_i32(choice.pos.1));
            w.push_str(&choice.text);
            let fallback_width = choice.text.chars().count() as i64 * m.default_moji_size;
            w.push_i32(Self::save_i32(if choice.size.0 != 0 {
                choice.size.0
            } else {
                fallback_width
            }));
            w.push_i32(Self::save_i32(if choice.size.1 != 0 {
                choice.size.1
            } else {
                m.default_moji_size
            }));
            w.push_extend_items(&choice.glyphs, |w, glyph| {
                Self::write_cpp_mwnd_glyph(w, glyph)
            });
        }
    }

    fn read_cpp_mwnd_selection(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        m: &mut runtime::globals::MwndState,
    ) -> Result<()> {
        let _template = rd.i32()?;
        for _ in 0..10 {
            let _ = rd.i32()?;
        }
        let disp_item_count = rd.i32()?.max(0) as usize;
        let cancel_enable = rd.bool()?;
        let count = rd.i32()?.max(0) as usize;
        let mut choices = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = rd.i32()? as i64;
            let x = rd.i32()? as i64;
            let y = rd.i32()? as i64;
            let text = rd.string()?;
            let sx = rd.i32()? as i64;
            let sy = rd.i32()? as i64;
            let glyphs = rd.extend_items(Self::read_cpp_mwnd_glyph)?;
            let color = glyphs
                .first()
                .map(|glyph| glyph.moji_color_no)
                .unwrap_or(m.default_moji_color);
            choices.push(runtime::globals::MwndSelectionChoice {
                text,
                kind,
                color,
                pos: (x, y),
                size: (sx, sy),
                hit_size: (0, 0),
                glyphs,
            });
        }
        if !choices.is_empty() || cancel_enable {
            m.selection = Some(runtime::globals::MwndSelectionState {
                choices,
                disp_item_count,
                cursor: 0,
                cancel_enable,
                close_mwnd: false,
                pressed: None,
            });
        }
        Ok(())
    }

    fn write_cpp_mwnd(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        m: &runtime::globals::MwndState,
    ) {
        // C_elm_mwnd::PARAM (43 consecutive i32 fields).
        let (window_x, window_y) = m.window_pos.unwrap_or((0, 0));
        let (window_w, window_h) = m.window_size.unwrap_or((0, 0));
        let (msg_x, msg_y) = m.message_pos.unwrap_or((0, 0));
        let (margin_l, margin_t, margin_r, margin_b) = m.message_margin.unwrap_or((0, 0, 0, 0));
        let (cnt_x, cnt_y) = m.window_moji_cnt.unwrap_or((0, 0));
        for value in [
            m.order,
            m.layer,
            m.world,
            m.novel_mode,
            m.mwnd_extend_type,
            window_x,
            window_y,
            window_w,
            window_h,
            msg_x,
            msg_y,
            margin_l,
            margin_t,
            margin_r,
            margin_b,
            cnt_x,
            cnt_y,
            m.name_disp_mode,
            m.name_bracket,
            m.name_extend_type,
            m.name_window_align,
            m.name_window_pos.0,
            m.name_window_pos.1,
            m.name_window_size.0,
            m.name_window_size.1,
            m.name_window_rect.0,
            m.name_window_rect.1,
            m.name_window_rect.2,
            m.name_window_rect.3,
            m.name_message_pos.0,
            m.name_message_pos.1,
            m.name_message_pos_rep.0,
            m.name_message_pos_rep.1,
            m.name_message_margin.0,
            m.name_message_margin.1,
            m.name_message_margin.2,
            m.name_message_margin.3,
            m.overflow_check_size,
            m.face_hide_name,
            m.open_anime_type,
            m.open_anime_time,
            m.close_anime_type,
            m.close_anime_time,
        ] {
            w.push_i32(Self::save_i32(value));
        }
        w.push_i32(Self::save_i32(m.time));
        w.push_bool(m.msg_block_started);
        w.push_bool(m.auto_proc_ready);
        w.push_bool(m.open);
        w.push_bool(m.name_appear);
        w.push_bool(m.clear_ready);
        w.push_i32(Self::save_i32(m.auto_mode_end_moji_cnt));
        w.push_i32(Self::save_i32(m.target_msg_no));
        w.push_bool(m.slide_msg);
        w.push_i32(Self::save_i32(m.slide_time));
        w.push_i32(m.koe.map(|value| Self::save_i32(value.0)).unwrap_or(-1));
        w.push_bool(m.koe_play_flag || m.koe.is_some());
        for (ty, time, start) in [
            m.saved_open_anime.unwrap_or((-1, 0, 0)),
            m.saved_close_anime.unwrap_or((-1, 0, 0)),
        ] {
            w.push_i32(Self::save_i32(ty));
            w.push_i32(Self::save_i32(time));
            w.push_i32(Self::save_i32(start));
        }

        w.push_i32((m.message_pages.len() + 1).min(i32::MAX as usize) as i32);
        for page in &m.message_pages {
            Self::write_cpp_mwnd_message(w, m, page);
        }
        let active = Self::active_mwnd_message_page(m);
        Self::write_cpp_mwnd_message(w, m, &active);
        self.write_cpp_mwnd_waku(w, m, false);
        Self::write_cpp_mwnd_name(w, m);
        self.write_cpp_mwnd_waku(w, m, true);
        Self::write_cpp_mwnd_selection(w, m);
    }

    fn read_cpp_mwnd(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::MwndState> {
        let mut m = runtime::globals::MwndState::default();
        // Persisted parameters are authoritative, but font defaults and WAKU
        // button resources still need the non-destructive template hydration.
        m.loaded_from_save = true;
        m.order = rd.i32()? as i64;
        m.layer = rd.i32()? as i64;
        m.world = rd.i32()? as i64;
        m.novel_mode = rd.i32()? as i64;
        m.mwnd_extend_type = rd.i32()? as i64;
        m.window_pos = Some((rd.i32()? as i64, rd.i32()? as i64));
        m.window_size = Some((rd.i32()? as i64, rd.i32()? as i64));
        m.message_pos = Some((rd.i32()? as i64, rd.i32()? as i64));
        m.message_margin = Some((
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
        ));
        m.window_moji_cnt = Some((rd.i32()? as i64, rd.i32()? as i64));
        m.name_disp_mode = rd.i32()? as i64;
        m.name_bracket = rd.i32()? as i64;
        m.name_extend_type = rd.i32()? as i64;
        m.name_window_align = rd.i32()? as i64;
        m.name_window_pos = (rd.i32()? as i64, rd.i32()? as i64);
        m.name_window_size = (rd.i32()? as i64, rd.i32()? as i64);
        m.name_window_rect = (
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
        );
        m.name_message_pos = (rd.i32()? as i64, rd.i32()? as i64);
        m.name_message_pos_rep = (rd.i32()? as i64, rd.i32()? as i64);
        m.name_message_margin = (
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
            rd.i32()? as i64,
        );
        m.overflow_check_size = rd.i32()? as i64;
        m.face_hide_name = rd.i32()? as i64;
        m.open_anime_type = rd.i32()? as i64;
        m.open_anime_time = rd.i32()? as i64;
        m.close_anime_type = rd.i32()? as i64;
        m.close_anime_time = rd.i32()? as i64;
        m.time = rd.i32()? as i64;
        m.msg_block_started = rd.bool()?;
        m.auto_proc_ready = rd.bool()?;
        m.window_appear = rd.bool()?;
        m.open = m.window_appear;
        m.name_appear = rd.bool()?;
        m.clear_ready = rd.bool()?;
        m.auto_mode_end_moji_cnt = rd.i32()? as i64;
        m.target_msg_no = rd.i32()? as i64;
        m.slide_msg = rd.bool()?;
        m.slide_time = rd.i32()? as i64;
        let koe_no = rd.i32()? as i64;
        m.koe_play_flag = rd.bool()?;
        if m.koe_play_flag {
            m.koe = Some((koe_no, 0));
        }
        m.saved_open_anime = Some((rd.i32()? as i64, rd.i32()? as i64, rd.i32()? as i64));
        m.saved_close_anime = Some((rd.i32()? as i64, rd.i32()? as i64, rd.i32()? as i64));
        m.open_anime_start_time = m.saved_open_anime.unwrap().2;
        m.close_anime_start_time = m.saved_close_anime.unwrap().2;

        let message_count = rd.i32()?.max(0) as usize;
        let mut pages = Vec::with_capacity(message_count.max(1));
        for _ in 0..message_count {
            pages.push(Self::read_cpp_mwnd_message(rd, &mut m)?);
        }
        let active_index = m
            .target_msg_no
            .clamp(0, pages.len().saturating_sub(1) as i64) as usize;
        if let Some(active) = pages.get(active_index).cloned() {
            m.message_pages = pages[..active_index].to_vec();
            m.msg_text = active.msg_text;
            m.glyphs = active.glyphs;
            m.disp_moji_cnt = active.disp_moji_cnt;
            m.hide_moji_cnt = active.hide_moji_cnt;
            m.cur_msg_type = active.cur_msg_type;
            m.cur_msg_type_decided = active.cur_msg_type_decided;
            m.ruby_start_pos = active.ruby_start_pos;
            m.ruby_start_ready = active.ruby_start_ready;
            m.cursor_pos = active.cursor_pos;
            m.moji_rep_pos = active.moji_rep_pos;
            m.indent_pos = active.indent_pos;
            m.indent_moji = active.indent_moji;
            m.indent_count = active.indent_count;
            m.line_head = active.line_head;
            m.ruby_pending = active.ruby_pending;
            m.moji_size = active.moji_size;
            m.moji_color = active.moji_color;
            m.shadow_color = active.shadow_color;
            m.fuchi_color = active.fuchi_color;
            m.chara_moji_color = active.chara_moji_color;
            m.chara_shadow_color = active.chara_shadow_color;
            m.chara_fuchi_color = active.chara_fuchi_color;
            m.msgbtn = active.msgbtn;
        }
        let mut reveal_index = 0usize;
        for page in &mut m.message_pages {
            for glyph in &mut page.glyphs {
                if !glyph.ruby {
                    reveal_index += 1;
                }
                glyph.reveal_index = reveal_index.max(1);
            }
        }
        for glyph in &mut m.glyphs {
            if !glyph.ruby {
                reveal_index += 1;
            }
            glyph.reveal_index = reveal_index.max(1);
        }
        Self::read_cpp_mwnd_waku(rd, &mut m, false)?;
        Self::read_cpp_mwnd_name(rd, &mut m)?;
        Self::read_cpp_mwnd_waku(rd, &mut m, true)?;
        Self::read_cpp_mwnd_selection(rd, &mut m)?;
        Ok(m)
    }

    fn write_cpp_world(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        world: &runtime::globals::WorldState,
        with_orbit: bool,
    ) {
        w.push_i32(world.mode);
        for e in [
            &world.camera_eye_x,
            &world.camera_eye_y,
            &world.camera_eye_z,
            &world.camera_pint_x,
            &world.camera_pint_y,
            &world.camera_pint_z,
            &world.camera_up_x,
            &world.camera_up_y,
            &world.camera_up_z,
        ] {
            Self::write_cpp_int_event_raw(w, e);
        }
        w.push_i32(world.camera_view_angle);
        w.push_i32(world.mono);
        if with_orbit {
            let orbit = &world.camera_eye_xz_eve;
            w.push_i32(orbit.cur_time);
            w.push_i32(orbit.end_time);
            w.push_i32(orbit.delay_time);
            w.push_i32(orbit.loop_type);
            w.push_i32(orbit.speed_type);
        }
        for v in [world.order, world.layer, world.wipe_copy, world.wipe_erase] {
            w.push_i32(v);
        }
    }

    fn read_world_orbit(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::WorldRotateEvent> {
        // S_tnm_camera_event_2 stores timing only. The X and Z events hold the endpoints.
        Ok(runtime::globals::WorldRotateEvent {
            cur_time: rd.i32()?,
            end_time: rd.i32()?,
            delay_time: rd.i32()?,
            loop_type: rd.i32()?,
            speed_type: rd.i32()?,
            ..Default::default()
        })
    }

    fn read_world_list(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<Vec<runtime::globals::WorldState>> {
        // Stage records exist both with the 20-byte XZ event (444 bytes)
        // and without it (424 bytes), independently of the object layout.
        let with_orbit = rd.fixed_record_size()? == Some(444);
        let mut index = 0;
        rd.fixed_items(|rd| {
            let world = Self::read_cpp_world(rd, index, with_orbit)?;
            index += 1;
            Ok(world)
        })
    }

    fn read_cpp_world(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        world_no: i32,
        with_orbit: bool,
    ) -> Result<runtime::globals::WorldState> {
        match rd.layout {
            NativeLocalLayout::ShortElements => return Self::read_short_world(rd, world_no),
            NativeLocalLayout::Early | NativeLocalLayout::Indexed => {
                return Self::read_early_world(rd, world_no);
            }
            NativeLocalLayout::Legacy | NativeLocalLayout::Current => {}
        }
        let mut world = runtime::globals::WorldState::new(world_no);
        world.mode = rd.i32()?;
        world.camera_eye_x = Self::read_cpp_int_event_raw(rd)?;
        world.camera_eye_y = Self::read_cpp_int_event_raw(rd)?;
        world.camera_eye_z = Self::read_cpp_int_event_raw(rd)?;
        world.camera_pint_x = Self::read_cpp_int_event_raw(rd)?;
        world.camera_pint_y = Self::read_cpp_int_event_raw(rd)?;
        world.camera_pint_z = Self::read_cpp_int_event_raw(rd)?;
        world.camera_up_x = Self::read_cpp_int_event_raw(rd)?;
        world.camera_up_y = Self::read_cpp_int_event_raw(rd)?;
        world.camera_up_z = Self::read_cpp_int_event_raw(rd)?;
        world.camera_view_angle = rd.i32()?;
        world.mono = rd.i32()?;
        if with_orbit {
            let mut orbit = Self::read_world_orbit(rd)?;
            orbit.start_x = world.camera_eye_x.start_value;
            orbit.start_z = world.camera_eye_z.start_value;
            orbit.end_x = world.camera_eye_x.end_value;
            orbit.end_z = world.camera_eye_z.end_value;
            world.camera_eye_xz_eve = orbit;
        }
        world.order = rd.i32()?;
        world.layer = rd.i32()?;
        world.wipe_copy = rd.i32()?;
        world.wipe_erase = rd.i32()?;
        Ok(world)
    }

    fn write_cpp_effect(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        e: &runtime::globals::ScreenEffectState,
    ) {
        for ev in [
            &e.x,
            &e.y,
            &e.z,
            &e.mono,
            &e.reverse,
            &e.bright,
            &e.dark,
            &e.color_r,
            &e.color_g,
            &e.color_b,
            &e.color_rate,
            &e.color_add_r,
            &e.color_add_g,
            &e.color_add_b,
        ] {
            Self::write_cpp_int_event_raw(w, ev);
        }
        for v in [
            e.begin_order,
            e.end_order,
            e.begin_layer,
            e.end_layer,
            e.wipe_copy,
            e.wipe_erase,
        ] {
            w.push_i32(v);
        }
    }

    fn read_cpp_effect(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::ScreenEffectState> {
        let mut e = runtime::globals::ScreenEffectState::default();
        e.x = Self::read_cpp_int_event_raw(rd)?;
        e.y = Self::read_cpp_int_event_raw(rd)?;
        e.z = Self::read_cpp_int_event_raw(rd)?;
        e.mono = Self::read_cpp_int_event_raw(rd)?;
        e.reverse = Self::read_cpp_int_event_raw(rd)?;
        e.bright = Self::read_cpp_int_event_raw(rd)?;
        e.dark = Self::read_cpp_int_event_raw(rd)?;
        e.color_r = Self::read_cpp_int_event_raw(rd)?;
        e.color_g = Self::read_cpp_int_event_raw(rd)?;
        e.color_b = Self::read_cpp_int_event_raw(rd)?;
        e.color_rate = Self::read_cpp_int_event_raw(rd)?;
        e.color_add_r = Self::read_cpp_int_event_raw(rd)?;
        e.color_add_g = Self::read_cpp_int_event_raw(rd)?;
        e.color_add_b = Self::read_cpp_int_event_raw(rd)?;
        e.begin_order = rd.i32()?;
        e.end_order = rd.i32()?;
        e.begin_layer = rd.i32()?;
        e.end_layer = rd.i32()?;
        e.wipe_copy = rd.i32()?;
        e.wipe_erase = rd.i32()?;
        Ok(e)
    }

    fn write_cpp_quake(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        q: &runtime::globals::ScreenQuakeState,
    ) {
        w.push_i32(q.quake_type);
        w.push_i32(q.vec);
        w.push_i32(q.power);
        w.push_i32(q.cur_time);
        w.push_i32(q.total_time);
        w.push_i32(if q.ending { 1 } else { 0 });
        w.push_i32(q.end_cur_time);
        w.push_i32(q.end_total_time);
        w.push_i32(q.cnt);
        w.push_i32(q.end_cnt);
        w.push_i32(q.center_x);
        w.push_i32(q.center_y);
        w.push_i32(q.begin_order);
        w.push_i32(q.end_order);
    }

    fn read_cpp_quake(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::ScreenQuakeState> {
        let mut q = runtime::globals::ScreenQuakeState::default();
        q.quake_type = rd.i32()?;
        q.vec = rd.i32()?;
        q.power = rd.i32()?;
        q.cur_time = rd.i32()?;
        q.total_time = rd.i32()?;
        q.ending = rd.i32()? != 0;
        q.end_cur_time = rd.i32()?;
        q.end_total_time = rd.i32()?;
        q.cnt = rd.i32()?;
        q.end_cnt = rd.i32()?;
        q.center_x = rd.i32()?;
        q.center_y = rd.i32()?;
        q.begin_order = rd.i32()?;
        q.end_order = rd.i32()?;
        Ok(q)
    }

    fn cpp_btn_select_param(&self, state: &runtime::globals::BtnSelectRuntimeState) -> [i64; 28] {
        if let Some(saved) = state.saved_cur_param {
            return saved;
        }

        // C_elm_btn_select::init initializes an empty m_def/m_cur with only
        // btn_action_no set to -1.  set_template() then replaces every field
        // below from Gameexe.ini and copies m_def into m_cur.
        let mut param = [0i64; 28];
        param[20] = -1;
        let Some(tmpl) = (state.template_no >= 0)
            .then(|| {
                self.ctx
                    .tables
                    .sel_btn_templates
                    .get(state.template_no as usize)
            })
            .flatten()
        else {
            return param;
        };
        param = [
            tmpl.base_pos.0,
            tmpl.base_pos.1,
            tmpl.rep_pos.0,
            tmpl.rep_pos.1,
            tmpl.x_align,
            tmpl.y_align,
            tmpl.max_y_cnt,
            tmpl.line_width,
            tmpl.moji_cnt,
            tmpl.moji_pos.0,
            tmpl.moji_pos.1,
            tmpl.moji_size,
            tmpl.moji_space.0,
            tmpl.moji_space.1,
            tmpl.moji_x_align,
            tmpl.moji_y_align,
            tmpl.moji_color,
            tmpl.moji_hit_color,
            self.ctx.tables.mwnd_render.shadow_color,
            self.ctx.tables.mwnd_render.fuchi_color,
            tmpl.btn_action_no,
            tmpl.open_anime_type,
            tmpl.open_anime_time,
            tmpl.close_anime_type,
            tmpl.close_anime_time,
            tmpl.decide_anime_type,
            tmpl.decide_anime_time,
            state.sync_type,
        ];
        param
    }

    fn synthesize_cpp_btn_select_glyphs(
        &self,
        text: &str,
        param: &[i64; 28],
        color: i64,
        appeared: bool,
    ) -> Vec<runtime::globals::MwndGlyphState> {
        let size = param[11];
        let space_x = param[12];
        let mut x = 0i64;
        let mut glyphs = Vec::with_capacity(text.chars().count());
        for display in self.ctx.font_cache.layout_profile().chars(text) {
            let ch = display.ch;
            glyphs.push(runtime::globals::MwndGlyphState {
                moji_type: 0,
                code: ch as u32 as i32,
                ch,
                x: param[9].saturating_add(x),
                y: param[10],
                size,
                moji_color_no: color,
                shadow_color_no: param[18],
                fuchi_color_no: param[19],
                shadow: param[18] >= 0,
                fuchi: param[19] >= 0,
                bold: false,
                reveal_index: glyphs.len().saturating_add(1),
                ruby: false,
                appeared,
                message_button: None,
            });
            let full_advance = size.saturating_add(space_x);
            let columns = self.ctx.font_cache.layout_profile().columns(ch);
            x = x.saturating_add(
                if self.ctx.font_cache.layout_profile().uses_font_metrics(ch) {
                    self.ctx.font_cache.display_cell_width(ch, full_advance)
                } else if columns == 0 {
                    0
                } else if columns == 1 {
                    full_advance / 2
                } else {
                    full_advance
                },
            );
        }

        // C_elm_btn_select_item::set_msg removes one trailing spacing unit
        // before applying horizontal/vertical alignment to every glyph.
        let total_x = if glyphs.is_empty() {
            0
        } else {
            x.saturating_sub(space_x)
        };
        let rep_x = match param[14] {
            1 => -total_x / 2,
            2 => -total_x,
            _ => 0,
        };
        let rep_y = match param[15] {
            1 => -size / 2,
            2 => -size,
            _ => 0,
        };
        for glyph in &mut glyphs {
            glyph.x = glyph.x.saturating_add(rep_x);
            glyph.y = glyph.y.saturating_add(rep_y);
        }
        glyphs
    }

    fn write_cpp_btn_select(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        state: Option<&runtime::globals::BtnSelectRuntimeState>,
    ) {
        let empty = runtime::globals::BtnSelectRuntimeState::default();
        let state = state.unwrap_or(&empty);
        let param = self.cpp_btn_select_param(state);
        w.push_i32(Self::save_i32(state.template_no));
        for value in param {
            w.push_i32(Self::save_i32(value));
        }
        w.push_bool(state.appear_flag);
        w.push_bool(state.processing_flag_0);
        w.push_bool(state.processing_flag_1);
        w.push_bool(state.processing_flag_2);
        w.push_bool(state.cancel_enable);
        w.push_bool(state.capture_flag);
        w.push_str(&state.sel_start_call_scn);
        w.push_i32(Self::save_i32(state.sel_start_call_z_no));

        let loaded = state.saved_cur_param.is_some();
        w.push_extend_items(&state.choices, |w, choice| {
            let item_template_no = if choice.template_no >= 0 {
                choice.template_no
            } else {
                state.template_no
            };
            let item_template = (item_template_no >= 0)
                .then(|| {
                    self.ctx
                        .tables
                        .sel_btn_templates
                        .get(item_template_no as usize)
                })
                .flatten();
            let base_file = if loaded || !choice.base_file.is_empty() {
                choice.base_file.as_str()
            } else {
                item_template.map(|t| t.base_file.as_str()).unwrap_or("")
            };
            let filter_file = if loaded || !choice.filter_file.is_empty() {
                choice.filter_file.as_str()
            } else {
                item_template.map(|t| t.filter_file.as_str()).unwrap_or("")
            };
            let color = if choice.color >= 0 {
                choice.color
            } else {
                param[16]
            };
            let relative_x = choice.pos.0.saturating_sub(param[0]);
            let relative_y = choice.pos.1.saturating_sub(param[1]);
            let generated;
            let glyphs = if choice.glyphs.is_empty() {
                generated = self.synthesize_cpp_btn_select_glyphs(
                    &choice.text,
                    &param,
                    color,
                    state.appear_flag
                        || state.processing_flag_0
                        || state.processing_flag_1
                        || state.processing_flag_2,
                );
                generated.as_slice()
            } else {
                choice.glyphs.as_slice()
            };

            w.push_i32(Self::save_i32(item_template_no));
            w.push_str(base_file);
            w.push_str(filter_file);
            w.push_str(&choice.text);
            w.push_i32(Self::save_i32(choice.item_type));
            w.push_i32(Self::save_i32(color));
            w.push_i32(Self::save_i32(relative_x));
            w.push_i32(Self::save_i32(relative_y));
            w.push_extend_items(glyphs, |w, glyph| Self::write_cpp_mwnd_glyph(w, glyph));
        });
    }

    fn read_cpp_btn_select(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::BtnSelectRuntimeState> {
        let template_no = rd.i32()? as i64;
        let mut param = [0i64; 28];
        for value in &mut param {
            *value = rd.i32()? as i64;
        }
        if rd.extended_native {
            rd.skip(8)?;
        }
        let appear_flag = rd.bool()?;
        let processing_flag_0 = rd.bool()?;
        let processing_flag_1 = rd.bool()?;
        let processing_flag_2 = rd.bool()?;
        let cancel_enable = rd.bool()?;
        let capture_flag = rd.bool()?;
        let sel_start_call_scn = rd.string()?;
        let sel_start_call_z_no = rd.i32()? as i64;
        let choices = rd.extend_items(|rd| {
            let item_template_no = rd.i32()? as i64;
            let base_file = rd.string()?;
            let filter_file = rd.string()?;
            let text = rd.string()?;
            let item_type = rd.i32()? as i64;
            let color = rd.i32()? as i64;
            let relative_x = rd.i32()? as i64;
            let relative_y = rd.i32()? as i64;
            let glyphs = rd.extend_items(Self::read_cpp_mwnd_glyph)?;
            Ok(runtime::globals::BtnSelectChoiceState {
                template_no: item_template_no,
                base_file,
                filter_file,
                text,
                item_type,
                color,
                pos: (
                    param[0].saturating_add(relative_x),
                    param[1].saturating_add(relative_y),
                ),
                size: (0, 0),
                glyphs,
            })
        })?;
        let cursor = choices
            .iter()
            .position(|choice| choice.item_type == 1)
            .unwrap_or(0);

        Ok(runtime::globals::BtnSelectRuntimeState {
            template_no,
            saved_cur_param: Some(param),
            choices,
            cursor,
            pressed_index: None,
            pressed_inside: false,
            cancel_enable,
            capture_flag,
            // load() calls restruct_template() after init_work_variable().  The
            // saved processing flags are restored, but m_sync_type and every
            // animation work member remain zero exactly as in the C++ object.
            started: processing_flag_0,
            result: 0,
            sync_type: 0,
            read_flag_scene_no: -1,
            read_flag_flag_no: -1,
            sel_start_call_scn,
            sel_start_call_z_no,
            appear_flag,
            open_anime_type: 0,
            open_anime_time: 0,
            open_anime_cur_time: 0,
            close_anime_type: 0,
            close_anime_time: 0,
            close_anime_cur_time: 0,
            decide_anime_type: 0,
            decide_anime_time: 0,
            decide_anime_cur_time: 0,
            decide_sel_no: -1,
            processing_flag_0,
            processing_flag_1,
            processing_flag_2,
            capture_now_flag: false,
            result_delivered: false,
        })
    }

    fn write_cpp_stage(&self, w: &mut crate::original_save::OriginalStreamWriter, stage_idx: i64) {
        let _perf = crate::perf_trace::Span::new("save.stage");
        let form_id = crate::runtime::forms::stage::normal_stage_form_id(&self.ctx);
        let st = self.ctx.globals.stage_forms.get(&form_id);
        let empty_groups: Vec<runtime::globals::GroupState> = Vec::new();
        let empty_objects: Vec<runtime::globals::ObjectState> = Vec::new();
        let empty_mwnds: Vec<runtime::globals::MwndState> = Vec::new();
        let empty_worlds: Vec<runtime::globals::WorldState> = Vec::new();
        let empty_effects: Vec<runtime::globals::ScreenEffectState> = Vec::new();
        let empty_quakes: Vec<runtime::globals::ScreenQuakeState> = Vec::new();
        let groups = st
            .and_then(|s| s.group_lists.get(&stage_idx))
            .unwrap_or(&empty_groups);
        let objects = st
            .and_then(|s| s.object_lists.get(&stage_idx))
            .unwrap_or(&empty_objects);
        let mwnds = st
            .and_then(|s| s.mwnd_lists.get(&stage_idx))
            .unwrap_or(&empty_mwnds);
        let worlds = st
            .and_then(|s| s.world_lists.get(&stage_idx))
            .unwrap_or(&empty_worlds);
        let effects = st
            .and_then(|s| s.effect_lists.get(&stage_idx))
            .unwrap_or(&empty_effects);
        let quakes = st
            .and_then(|s| s.quake_lists.get(&stage_idx))
            .unwrap_or(&empty_quakes);
        w.push_fixed_items(groups, |w, g| self.write_cpp_group(w, g));
        w.push_fixed_items(objects, |w, obj| {
            self.write_cpp_object_in_stage(w, obj, stage_idx)
        });
        w.push_fixed_items(mwnds, |w, m| self.write_cpp_mwnd(w, m));
        let btn_select = if stage_idx == 1 {
            Some(&self.ctx.globals.selbtn)
        } else {
            st.and_then(|stage| stage.btn_select_states.get(&stage_idx))
        };
        self.write_cpp_btn_select(w, btn_select);
        // Keep existing saves byte-compatible when there is no orbit to resume.
        // All records in one fixed array must have the same stride.
        let with_orbit = worlds
            .iter()
            .any(|world| world.camera_eye_xz_eve.is_active());
        w.push_fixed_items(worlds, |w, world| {
            self.write_cpp_world(w, world, with_orbit)
        });
        w.push_fixed_items(effects, |w, e| self.write_cpp_effect(w, e));
        w.push_fixed_items(quakes, |w, q| self.write_cpp_quake(w, q));
    }

    fn read_cpp_stage(
        &self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        stage_idx: i64,
    ) -> Result<(
        runtime::globals::StageFormState,
        runtime::globals::BtnSelectRuntimeState,
    )> {
        // Stage parsing has no runtime side effects. Retry only in a separate
        // reader and commit the cursor after a complete, exactly-sized parse.
        let mut candidate = rd.clone();
        candidate.legacy_object_layout = false;
        match self.read_cpp_stage_layout(&mut candidate, stage_idx) {
            Ok(stage) => {
                *rd = candidate;
                Ok(stage)
            }
            Err(native_error) => {
                let mut candidate = rd.clone();
                candidate.legacy_object_layout = true;
                let stage = self
                    .read_cpp_stage_layout(&mut candidate, stage_idx)
                    .with_context(|| {
                        format!(
                            "native stage parse failed: {native_error:#}; legacy parse also failed"
                        )
                    })?;
                *rd = candidate;
                Ok(stage)
            }
        }
    }

    fn read_cpp_stage_layout(
        &self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        stage_idx: i64,
    ) -> Result<(
        runtime::globals::StageFormState,
        runtime::globals::BtnSelectRuntimeState,
    )> {
        let mut st = runtime::globals::StageFormState::default();
        st.initialized_from_gameexe = true;
        st.group_lists
            .insert(stage_idx, rd.fixed_items(|rd| Self::read_cpp_group(rd))?);
        let objects = if rd.layout == NativeLocalLayout::Legacy {
            let mut slot = 0;
            rd.fixed_items(|rd| {
                let saved = self.native_object_slot_saved(slot);
                slot += 1;
                if saved {
                    Self::read_cpp_object(rd)
                } else {
                    Ok(Default::default())
                }
            })
        } else {
            rd.fixed_items_exact(|rd| Self::read_cpp_object(rd))
        }
        .with_context(|| format!("stage {stage_idx} object array"))?;
        st.object_lists.insert(stage_idx, objects);
        st.mwnd_lists.insert(
            stage_idx,
            rd.fixed_items_exact(|rd| Self::read_cpp_mwnd(rd))
                .with_context(|| format!("stage {stage_idx} message window array"))?,
        );
        let btn_select = Self::read_cpp_btn_select(rd)?;
        st.btn_select_states.insert(stage_idx, btn_select.clone());
        let worlds = Self::read_world_list(rd)?;
        st.world_lists.insert(stage_idx, worlds);
        st.effect_lists
            .insert(stage_idx, rd.fixed_items(|rd| Self::read_cpp_effect(rd))?);
        st.quake_lists
            .insert(stage_idx, rd.fixed_items(|rd| Self::read_cpp_quake(rd))?);
        Ok((st, btn_select))
    }

    fn read_saved_stage(
        &mut self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        stage_idx: i64,
    ) -> Result<(
        runtime::globals::StageFormState,
        runtime::globals::BtnSelectRuntimeState,
    )> {
        let result = match rd.layout {
            NativeLocalLayout::ShortElements => self.read_short_stage(rd, stage_idx),
            _ => self.read_cpp_stage(rd, stage_idx),
        };
        result.with_context(|| format!("restore stage {stage_idx}"))
    }

    fn write_cpp_screen(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        let form_id = self.ctx.ids.form_global_screen;
        let screen = self
            .ctx
            .globals
            .screen_forms
            .get(&form_id)
            .cloned()
            .unwrap_or_else(|| runtime::forms::screen::initial_state(&self.ctx));
        w.push_fixed_items(&screen.effect_list, |w, e| self.write_cpp_effect(w, e));
        w.push_i32(screen.shake.shake_no);
        w.push_i32(screen.shake.cur_time);
        w.push_i32(screen.shake.cur_x);
        w.push_i32(screen.shake.cur_y);
        w.push_fixed_items(&screen.quake_list, |w, q| self.write_cpp_quake(w, q));
    }

    fn read_cpp_screen(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::ScreenFormState> {
        let effect_list = rd.fixed_items(|rd| Self::read_cpp_effect(rd))?;
        let mut shake = runtime::globals::ScreenShakeState::default();
        shake.shake_no = rd.i32()?;
        shake.cur_time = rd.i32()?;
        shake.cur_x = rd.i32()?;
        shake.cur_y = rd.i32()?;
        let quake_list = rd.fixed_items(|rd| Self::read_cpp_quake(rd))?;
        Ok(runtime::globals::ScreenFormState {
            effect_list,
            quake_list,
            shake,
        })
    }

    const ORIGINAL_PCMCH_DEFAULT_CNT: usize = 16;
    const ORIGINAL_PCMCH_MAX_CNT: usize = 256;

    fn original_pcmch_count(&self) -> usize {
        self.ctx
            .tables
            .gameexe
            .as_ref()
            .and_then(|cfg| {
                cfg.get_usize("#PCMCH.CNT")
                    .or_else(|| cfg.get_usize("PCMCH.CNT"))
            })
            .unwrap_or(Self::ORIGINAL_PCMCH_DEFAULT_CNT)
            .min(Self::ORIGINAL_PCMCH_MAX_CNT)
    }

    fn write_cpp_pcmch(&self, w: &mut crate::original_save::OriginalStreamWriter, ch: usize) {
        let state = self
            .ctx
            .globals
            .pcmch_persistent
            .get(ch)
            .cloned()
            .unwrap_or_default();
        w.push_str(&state.pcm_name);
        w.push_str(&state.bgm_name);
        w.push_i32(Self::save_i32(state.koe_no));
        w.push_i32(Self::save_i32(state.se_no));
        w.push_i32(Self::save_i32(state.volume_type));
        w.push_i32(Self::save_i32(state.chara_no));
        w.push_i32(self.ctx.pcm.slot_volume_raw(ch) as i32);
        w.push_i32(Self::save_i32(self.ctx.pcm.slot_resume_delay_ms(ch)));
        w.push_bool(state.loop_flag);
        w.push_bool(state.bgm_fade_target_flag);
        w.push_bool(state.bgm_fade2_target_flag);
        w.push_bool(state.bgm_fade_source_flag);
        w.push_bool(state.ready_flag);
    }

    fn read_cpp_pcmch(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::PcmChPersistentState> {
        Ok(runtime::globals::PcmChPersistentState {
            pcm_name: rd.string()?,
            bgm_name: rd.string()?,
            koe_no: rd.i32()? as i64,
            se_no: rd.i32()? as i64,
            volume_type: rd.i32()? as i64,
            chara_no: rd.i32()? as i64,
            volume: rd.i32()? as i64,
            delay_time: rd.i32()? as i64,
            fade_in_time: 0,
            loop_flag: rd.bool()?,
            bgm_fade_target_flag: rd.bool()?,
            bgm_fade2_target_flag: rd.bool()?,
            bgm_fade_source_flag: rd.bool()?,
            ready_flag: rd.bool()?,
        })
    }

    fn write_cpp_sound(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        // Exact C_elm_sound::save order: BGM, KOE, PCM, PCMCHLIST, SE, MOV.
        w.push_str(self.ctx.bgm.current_name().unwrap_or(""));
        w.push_i32(self.ctx.bgm.volume_raw() as i32);
        w.push_i32(Self::save_i32(self.ctx.bgm.save_delay_time_ms()));
        w.push_bool(self.ctx.bgm.save_loop_flag());
        w.push_bool(self.ctx.bgm.save_pause_flag());
        w.push_i32(self.ctx.koe.volume_raw() as i32);
        w.push_i32(self.ctx.pcm.volume_raw() as i32);
        let pcmch_count = self.original_pcmch_count();
        let channels: Vec<usize> = (0..pcmch_count).collect();
        w.push_fixed_items(&channels, |w, ch| self.write_cpp_pcmch(w, *ch));
        w.push_i32(self.ctx.se.volume_raw() as i32);
        w.push_str(self.ctx.globals.mov.file_name.as_deref().unwrap_or(""));
    }

    fn read_cpp_sound(
        &mut self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<()> {
        let _perf = crate::perf_trace::Span::new("load.sound");
        // The original local-load path reinitializes C_elm_sound before these
        // records are applied.  Stop every live Rust backend first so a saved
        // silent/one-shot state cannot leave pre-load playback running.
        let _ = self.ctx.bgm.stop();
        let _ = self.ctx.koe.stop(None);
        let _ = self.ctx.pcm.stop_all(None);
        let _ = self.ctx.se.stop(None);
        self.ctx.movie.stop();

        let bgm_regist_name = rd.string()?;
        let bgm_volume = rd.i32()?.clamp(0, 255) as u8;
        let bgm_delay_time = rd.i32()?.max(0) as i64;
        let bgm_loop_flag = rd.bool()?;
        let bgm_pause_flag = rd.bool()?;
        let koe_volume = rd.i32()?.clamp(0, 255) as u8;
        let pcm_volume = rd.i32()?.clamp(0, 255) as u8;
        let pcmch = rd.fixed_items(|rd| Self::read_cpp_pcmch(rd))?;
        let se_volume = rd.i32()?.clamp(0, 255) as u8;
        let mov_file_name = rd.string()?;

        {
            let (bgm, audio) = (&mut self.ctx.bgm, &mut self.ctx.audio);
            bgm.set_volume_raw(audio, bgm_volume)?;
            if !bgm_regist_name.is_empty()
                && (bgm_loop_flag || bgm_pause_flag || bgm_delay_time > 0)
            {
                // C_elm_bgm::load uses delay only as the restore predicate and
                // calls play(..., ready_flag, 0); preserve that behavior.
                if let Err(err) = bgm.play_name_script(
                    audio,
                    &bgm_regist_name,
                    bgm_loop_flag,
                    0,
                    0,
                    -1,
                    bgm_pause_flag,
                    0,
                ) {
                    log::error!("failed to restore BGM {:?}: {err:#}", bgm_regist_name);
                }
            }
        }
        {
            let (koe, audio) = (&mut self.ctx.koe, &mut self.ctx.audio);
            koe.set_volume_raw(audio, koe_volume)?;
        }
        {
            let (pcm, audio) = (&mut self.ctx.pcm, &mut self.ctx.audio);
            pcm.set_volume_raw(audio, pcm_volume)?;
        }
        {
            let (se, audio) = (&mut self.ctx.se, &mut self.ctx.audio);
            se.set_volume_raw(audio, se_volume)?;
        }

        self.ctx.globals.pcmch_persistent.clear();
        for (ch, state) in pcmch.into_iter().enumerate() {
            if let Err(err) =
                crate::runtime::forms::pcmch::restore_persistent_channel(&mut self.ctx, ch, state)
            {
                log::error!("failed to restore PCMCH[{ch}]: {err:#}");
            }
        }

        if mov_file_name.is_empty() {
            self.ctx.globals.mov.file_name = None;
            self.ctx.movie.stop();
        } else {
            self.ctx.globals.mov.file_name = Some(mov_file_name.clone());
            self.ctx.globals.mov.playing = false;
            if let Err(err) = self.ctx.movie.prepare(&mov_file_name) {
                log::error!(
                    "failed to restructure saved MOV {:?}: {err:#}",
                    mov_file_name
                );
            }
        }
        Ok(())
    }

    fn write_cpp_pcm_event(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        ev: &runtime::globals::PcmEventState,
    ) {
        let ty = ev.event_type;
        w.push_i32(ty);
        if ty == runtime::globals::PCM_EVENT_TYPE_LOOP
            || ty == runtime::globals::PCM_EVENT_TYPE_RANDOM
        {
            w.push_i32(ev.pcm_buf_no);
            w.push_i32(ev.volume_type);
            w.push_i32(ev.chara_no);
            w.push_bool(ev.bgm_fade_target_flag);
            w.push_bool(ev.bgm_fade2_target_flag);
            w.push_bool(ev.bgm_fade_source_flag);
            w.push_bool(ev.real_flag);
            w.push_bool(ev.time_type);
            w.push_extend_items(&ev.lines, |w, line| {
                w.push_str(&line.file_name);
                w.push_i32(line.min_time);
                w.push_i32(line.max_time);
                w.push_i32(line.probability);
            });
        }
    }

    fn read_cpp_pcm_event(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::PcmEventState> {
        let ty = rd.i32()?;
        let mut ev = runtime::globals::PcmEventState::default();
        if ty == runtime::globals::PCM_EVENT_TYPE_LOOP
            || ty == runtime::globals::PCM_EVENT_TYPE_RANDOM
        {
            let pcm_buf_no = rd.i32()?;
            let volume_type = rd.i32()?;
            let chara_no = rd.i32()?;
            let bgm_fade_target_flag = rd.bool()?;
            let bgm_fade2_target_flag = rd.bool()?;
            let bgm_fade_source_flag = rd.bool()?;
            let real_flag = rd.bool()?;
            let time_type = rd.bool()?;
            ev.lines = rd.extend_items(|rd| {
                Ok(runtime::globals::PcmEventLine {
                    file_name: rd.string()?,
                    min_time: rd.i32()?,
                    max_time: rd.i32()?,
                    probability: rd.i32()?,
                })
            })?;
            // C_elm_pcm_event::load restarts LOOP/RANDOM and intentionally
            // discards all scheduler working values. ONESHOT is not restored.
            ev.start(
                ty,
                pcm_buf_no,
                volume_type,
                chara_no,
                bgm_fade_target_flag,
                bgm_fade2_target_flag,
                bgm_fade_source_flag,
                real_flag,
                time_type,
            );
        }
        Ok(ev)
    }

    fn write_cpp_editbox(
        &self,
        w: &mut crate::original_save::OriginalStreamWriter,
        e: &runtime::globals::EditBoxState,
    ) {
        w.push_bool(e.created);
        w.push_i32(e.rect_x);
        w.push_i32(e.rect_y);
        w.push_i32(e.rect_w);
        w.push_i32(e.rect_h);
        w.push_i32(e.moji_size);
    }

    fn read_cpp_editbox(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::EditBoxState> {
        let mut e = runtime::globals::EditBoxState::default();
        e.created = rd.bool()?;
        e.rect_x = rd.i32()?;
        e.rect_y = rd.i32()?;
        e.rect_w = rd.i32()?;
        e.rect_h = rd.i32()?;
        e.moji_size = rd.i32()?;
        e.text.clear();
        Ok(e)
    }

    fn write_cpp_msg_back(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        // Borrow the history; SAVEPOINT need not clone every message string.
        let empty;
        let msgbk = match self.ctx.globals.msgbk_forms.values().next() {
            Some(history) => history,
            None => {
                empty = runtime::globals::MsgBackState::default();
                &empty
            }
        };
        w.push_i32(msgbk.history_cnt as i32);
        let count = msgbk.history_cnt.min(msgbk.history.len());
        for entry in msgbk.history.iter().take(count) {
            w.push_bool(entry.pct_flag);
            w.push_str(&entry.msg_str);
            w.push_str(&entry.original_name);
            w.push_str(&entry.disp_name);
            w.push_i32(entry.pct_pos_x);
            w.push_i32(entry.pct_pos_y);
            w.push_extend_i32_list(&entry.koe_no_list);
            w.push_extend_i32_list(&entry.chr_no_list);
            w.push_i32(Self::save_i32(entry.koe_play_no));
            w.push_str(&entry.debug_msg);
            w.push_i32(Self::save_i32(entry.scn_no));
            w.push_i32(Self::save_i32(entry.line_no));
            w.push_tid(&entry.save_id);
            w.push_bool(entry.save_id_check_flag);
        }
        w.push_i32(msgbk.history_start_pos as i32);
        w.push_i32(msgbk.history_last_pos as i32);
        w.push_i32(msgbk.history_insert_pos as i32);
        w.push_i32(if msgbk.new_msg_flag { 1 } else { 0 });
    }

    fn read_cpp_msg_back(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::MsgBackState> {
        if rd.layout == NativeLocalLayout::ShortElements {
            return Self::read_short_msg_back(rd);
        }
        if rd.layout.uses_early_records() {
            return Self::read_early_msg_back(rd);
        }
        // Newer builds append `save_id_check_flag` to every backlog entry. The
        // flag is a single byte, so a wrong guess desynchronizes the entry list
        // and the reader runs past the end of the stream. Probe the newest
        // layout first and keep it only when the whole section lines up.
        let mut probe = rd.clone();
        if let Ok(state) = Self::read_cpp_msg_back_entries(&mut probe, true) {
            *rd = probe;
            return Ok(state);
        }
        Self::read_cpp_msg_back_entries(rd, false)
    }

    fn read_cpp_msg_back_with_snapshot_tail(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<runtime::globals::MsgBackState> {
        if rd.layout == NativeLocalLayout::Legacy {
            // The per-entry save-ID check byte was introduced independently
            // of the local font fields. Validate the following snapshot tail
            // instead of assuming all font-less saves omit this byte.
            for check_flag in [true, false] {
                let mut probe = rd.clone();
                if let Ok(state) = Self::read_cpp_msg_back_entries(&mut probe, check_flag)
                    && Self::probe_local_snapshot_tail(&probe).is_ok()
                {
                    *rd = probe;
                    return Ok(state);
                }
            }
            bail!("unsupported or truncated legacy backlog/snapshot layout");
        }
        Self::read_cpp_msg_back(rd)
    }

    fn probe_local_snapshot_tail(
        rd: &crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<()> {
        let mut probe = rd.clone();
        let stock_len = probe.count(1)?;
        probe.skip(stock_len)?;
        let inner_count = probe.count(4)?;
        for _ in 0..inner_count {
            let len = probe.count(1)?;
            probe.skip(len)?;
        }
        let id_count = probe.count(14)?;
        probe.skip(id_count * 14)?;
        anyhow::ensure!(probe.remaining().is_empty(), "trailing local snapshot data");
        Ok(())
    }

    fn read_cpp_msg_back_entries(
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        has_save_id_check_flag: bool,
    ) -> Result<runtime::globals::MsgBackState> {
        let cnt = rd.i32()?.max(0) as usize;
        let mut st = runtime::globals::MsgBackState::default();
        st.history.clear();
        for _ in 0..cnt {
            let mut entry = runtime::globals::MsgBackEntry::default();
            entry.pct_flag = rd.bool()?;
            entry.msg_str = rd.string()?;
            entry.original_name = rd.string()?;
            entry.disp_name = rd.string()?;
            entry.pct_pos_x = rd.i32()?;
            entry.pct_pos_y = rd.i32()?;
            entry.koe_no_list = rd.extend_i32_list()?;
            entry.chr_no_list = rd.extend_i32_list()?;
            entry.koe_play_no = rd.i32()? as i64;
            entry.debug_msg = rd.string()?;
            entry.scn_no = rd.i32()? as i64;
            entry.line_no = rd.i32()? as i64;
            entry.save_id = rd.tid()?;
            entry.save_id_check_flag = if has_save_id_check_flag {
                rd.bool()?
            } else {
                false
            };
            st.history.push(entry);
        }
        st.history_cnt = cnt;
        st.history_cnt_max = cnt.max(256);
        st.history_start_pos = rd.i32()?.max(0) as usize;
        st.history_last_pos = rd.i32()?.max(0) as usize;
        st.history_insert_pos = rd.i32()?.max(0) as usize;
        st.new_msg_flag = rd.i32()? != 0;
        if st.history.len() < st.history_cnt_max {
            st.history
                .resize_with(st.history_cnt_max, runtime::globals::MsgBackEntry::default);
        }
        Ok(st)
    }

    fn parse_cpp_tail_state(
        &mut self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
        current_scene_name: &str,
    ) -> Result<Vec<CallFrame>> {
        let trace = std::env::var_os("SG_LOAD_TRACE").is_some();
        macro_rules! tail_mark {
            ($label:expr) => {
                if trace {
                    eprintln!(
                        "[SG_TAIL] {} pos={} remaining={}",
                        $label,
                        rd.position(),
                        rd.remaining().len()
                    );
                }
            };
        }
        tail_mark!("start");
        self.read_cpp_inc_prop_list(rd)?;
        tail_mark!("inc_prop");
        self.read_cpp_scene_prop_lists(rd, current_scene_name)?;
        tail_mark!("scene_props");

        let counter_list = rd.fixed_items(|rd| Self::read_cpp_counter_param(rd))?;
        tail_mark!("counters");
        if !counter_list.is_empty() {
            self.ctx.globals.counter_lists.insert(
                crate::runtime::forms::codes::FORM_GLOBAL_COUNTER,
                counter_list,
            );
        }

        let frame_action = Self::read_cpp_frame_action(rd)?;
        tail_mark!("frame_action");
        self.ctx
            .globals
            .frame_actions
            .insert(self.ctx.ids.form_global_frame_action, frame_action);

        let frame_action_ch = rd.fixed_items(|rd| Self::read_cpp_frame_action(rd))?;
        tail_mark!("frame_action_ch");
        if !frame_action_ch.is_empty() {
            self.ctx
                .globals
                .frame_action_lists
                .insert(self.ctx.ids.form_global_frame_action_ch, frame_action_ch);
        }

        let g00buf_files = rd.fixed_items(|rd| rd.string())?;
        tail_mark!("g00buf");
        self.ctx.globals.g00buf.clear();
        self.ctx.globals.g00buf_names.clear();
        self.ctx.globals.g00buf.resize(g00buf_files.len(), None);
        self.ctx
            .globals
            .g00buf_names
            .resize(g00buf_files.len(), None);
        for (idx, name) in g00buf_files.into_iter().enumerate() {
            if !name.is_empty() {
                self.ctx.globals.g00buf_names[idx] = Some(name.clone());
                if let Ok(img_id) = self.ctx.images.load_g00(&name, 0) {
                    self.ctx.globals.g00buf[idx] = Some(img_id);
                }
            }
        }

        let masks = rd.fixed_items(|rd| {
            let x_event = Self::read_cpp_int_event_raw(rd)?;
            let y_event = Self::read_cpp_int_event_raw(rd)?;
            let name = rd.string()?;
            Ok(runtime::globals::MaskState {
                name: if name.is_empty() { None } else { Some(name) },
                x_event,
                y_event,
                extra_int: std::collections::HashMap::new(),
                script_events: std::collections::HashMap::new(),
            })
        })?;
        tail_mark!("masks");
        if !masks.is_empty() {
            self.ctx.globals.mask_lists.insert(
                self.ctx.ids.form_global_mask,
                runtime::globals::MaskListState { masks },
            );
        }

        let mut st = runtime::globals::StageFormState::default();
        // Early engines saved one global world list before both stages.
        if rd.layout.uses_early_records() {
            let worlds = Self::read_world_list(rd)?;
            st.world_lists.insert(0, worlds.clone());
            st.world_lists.insert(1, worlds);
        }
        let (back, back_btn_select) = self.read_saved_stage(rd, 0)?;
        tail_mark!("stage_back");
        let (front, front_btn_select) = self.read_saved_stage(rd, 1)?;
        tail_mark!("stage_front");
        st.initialized_from_gameexe = true;
        st.group_lists.extend(back.group_lists);
        st.object_lists.extend(back.object_lists);
        st.mwnd_lists.extend(back.mwnd_lists);
        st.btn_select_states.extend(back.btn_select_states);
        st.world_lists.extend(back.world_lists);
        st.effect_lists.extend(back.effect_lists);
        st.quake_lists.extend(back.quake_lists);
        st.group_lists.extend(front.group_lists);
        st.object_lists.extend(front.object_lists);
        st.mwnd_lists.extend(front.mwnd_lists);
        st.btn_select_states.extend(front.btn_select_states);
        st.world_lists.extend(front.world_lists);
        st.effect_lists.extend(front.effect_lists);
        st.quake_lists.extend(front.quake_lists);
        let normal_stage_form_id = if self.ctx.ids.form_global_stage != 0 {
            self.ctx.ids.form_global_stage
        } else {
            runtime::forms::codes::FORM_GLOBAL_STAGE
        };
        self.ctx
            .globals
            .stage_forms
            .insert(normal_stage_form_id, st);
        if !back_btn_select.choices.is_empty() {
            runtime::forms::global::prepare_saved_stage_btnselitems(
                &mut self.ctx,
                0,
                back_btn_select,
            );
        }
        self.ctx.globals.selbtn = front_btn_select;
        if !self.ctx.globals.selbtn.choices.is_empty() {
            runtime::forms::global::prepare_stage_btnselitems(&mut self.ctx);
        }

        let screen = Self::read_cpp_screen(rd)?;
        tail_mark!("screen");
        self.ctx
            .globals
            .screen_forms
            .insert(self.ctx.ids.form_global_screen, screen);

        self.read_cpp_sound(rd)?;
        tail_mark!("sound");

        let pcm_events = rd.fixed_items(|rd| Self::read_cpp_pcm_event(rd))?;
        tail_mark!("pcm_events");
        if !pcm_events.is_empty() {
            self.ctx
                .globals
                .pcm_event_lists
                .insert(self.ctx.ids.form_global_pcm_event, pcm_events);
        }

        let mut editboxes = rd.fixed_items(|rd| Self::read_cpp_editbox(rd))?;
        tail_mark!("editboxes");
        if !editboxes.is_empty() {
            let screen_w = self.ctx.screen_w as i32;
            let screen_h = self.ctx.screen_h as i32;
            let display_mode_change_proc_cnt = self.ctx.globals.change_display_mode_proc_cnt;
            for eb in &mut editboxes {
                eb.design_screen_w = screen_w.max(1);
                eb.design_screen_h = screen_h.max(1);
                eb.update_rect(screen_w, screen_h);
                eb.frame(display_mode_change_proc_cnt);
            }
            let focused_idx = editboxes.iter().rposition(|eb| eb.created);
            let form_id = self.ctx.ids.form_global_editbox;
            self.ctx.globals.editbox_lists.insert(
                form_id,
                runtime::globals::EditBoxListState { boxes: editboxes },
            );
            self.ctx
                .set_focused_editbox(focused_idx.map(|idx| (form_id, idx)));
        }

        let call_cnt = rd.i32()?.max(0) as usize;
        let mut call_stack = Vec::with_capacity(call_cnt.max(1));
        for _ in 0..call_cnt {
            call_stack.push(self.read_cpp_call_frame(rd)?);
        }
        tail_mark!("call_stack");
        if call_stack.is_empty() {
            call_stack.push(self.scene_base_call());
        }

        let msg_back = Self::read_cpp_msg_back_with_snapshot_tail(rd)?;
        tail_mark!("msg_back");
        self.ctx
            .globals
            .msgbk_forms
            .insert(self.ctx.ids.form_global_msgbk, msg_back);

        self.ctx.restore_stacked_selection_stream(rd.len_bytes()?);
        tail_mark!("sel_save_stock");
        let inner_cnt = rd.i32()?.max(0) as usize;
        self.ctx.globals.syscom.inner_save_streams.clear();
        for _ in 0..inner_cnt {
            self.ctx
                .globals
                .syscom
                .inner_save_streams
                .push(rd.len_bytes()?);
        }
        tail_mark!("inner_saves");
        self.ctx.globals.syscom.inner_save_exists = self
            .ctx
            .globals
            .syscom
            .inner_save_streams
            .iter()
            .any(|s| !s.is_empty());
        let sel_save_cnt = rd.i32()?.max(0) as usize;
        self.ctx.globals.syscom.sel_save_ids.clear();
        for _ in 0..sel_save_cnt {
            self.ctx.globals.syscom.sel_save_ids.push(rd.tid()?);
        }
        tail_mark!("sel_saves");
        Ok(call_stack)
    }

    fn restore_saved_scene_stack(
        &mut self,
        frames: Vec<CallFrame>,
        current_scene_name: &str,
    ) -> Result<Vec<CallFrame>> {
        if std::env::var_os("SG_LOAD_TRACE").is_some() {
            for (index, frame) in frames.iter().enumerate() {
                eprintln!(
                    "[LOAD_SCENE_FRAME] index={index} owner={:?} return_pc=0x{:x} return_line={} ret_form={} excall={} action={}",
                    frame.return_scene_name,
                    frame.return_pc,
                    frame.return_line_no,
                    frame.ret_form,
                    frame.excall_proc,
                    frame.frame_action_proc,
                );
            }
        }
        // Rust saves written before scene metadata was retained have every
        // frame tagged with the active scene (or no tag at all). There is no
        // caller identity in those bytes, so treating them as one active
        // stack is the only non-guessing backward-compatible behavior.
        let has_boundary = frames.iter().any(|frame| {
            frame
                .return_scene_name
                .as_deref()
                .is_some_and(|name| name != current_scene_name)
        });
        if !has_boundary {
            // Legacy Rust saves wrote the active scene name into every call
            // frame and omitted scene_stack entirely. Summer Pockets' scene 0
            // is the scenario-flow dispatcher: story scene N returns at z=N+2.
            // Use that migration only when both the legacy signature and the
            // corresponding dispatcher label are present; otherwise do not
            // invent a caller.
            let legacy_active_only = !frames.is_empty()
                && frames
                    .iter()
                    .all(|frame| frame.return_scene_name.as_deref() == Some(current_scene_name));
            let current_scene_no = self
                .scene_pck_cache
                .as_ref()
                .and_then(|cache| cache.find_scene_no(current_scene_name));
            if legacy_active_only && current_scene_no.is_some_and(|no| no > 0) {
                let dispatcher_no = 0usize;
                let dispatcher_name = self
                    .scene_pck_cache
                    .as_ref()
                    .and_then(|cache| cache.find_scene_name(dispatcher_no))
                    .map(ToOwned::to_owned);
                if let (Some(scene_no), Some(scene_name)) = (current_scene_no, dispatcher_name) {
                    let mut stream = self.cached_scene_stream(dispatcher_no)?;
                    let z_no = scene_no + 2;
                    if stream.jump_to_z_label(z_no).is_ok() {
                        let user_cmd_names = stream.scn_cmd_name_map.clone();
                        let call_cmd_names = self
                            .scene_pck_cache
                            .as_ref()
                            .expect("scene pck cache initialized")
                            .inc_cmd_name_map
                            .clone();
                        let user_props = self
                            .scene_user_props
                            .remove(&dispatcher_no)
                            .unwrap_or_default();
                        self.scene_stack.push(SceneExecFrame {
                            stream,
                            user_cmd_names,
                            call_cmd_names,
                            int_stack: Vec::new(),
                            str_stack: Vec::new(),
                            element_points: Vec::new(),
                            call_stack: vec![self.scene_base_call()],
                            gosub_return_stack: Vec::new(),
                            user_props,
                            current_scene_no: Some(dispatcher_no),
                            current_scene_name: Some(scene_name),
                            current_line_no: -1,
                            ret_form: self.cfg.fm_int,
                            excall_proc: false,
                            frame_hook_proc: false,
                        });
                        log::warn!(
                            "[SG_SAVELOAD] migrated legacy caller continuation through scene 0 z{z_no}"
                        );
                    }
                }
            }
            return Ok(frames);
        }

        let mut groups: Vec<(String, Vec<CallFrame>)> = Vec::new();
        for frame in frames {
            let name = frame
                .return_scene_name
                .clone()
                .unwrap_or_else(|| current_scene_name.to_string());
            if groups
                .last()
                .map(|(last, _)| last == &name)
                .unwrap_or(false)
            {
                groups.last_mut().expect("group exists").1.push(frame);
            } else {
                groups.push((name, vec![frame]));
            }
        }
        let Some((last_name, last_frames)) = groups.pop() else {
            return Ok(vec![self.scene_base_call()]);
        };
        // `m_call_list` stores the continuations of the scenes that called the
        // active one, innermost last. When the innermost entry names the active
        // scene it is a call frame of that scene; when it names another scene,
        // that scene farcalled into the active one and belongs to the caller
        // chain as well - the active scene then starts from its base frame.
        let last_is_caller = !siglus_name_eq(&last_name, current_scene_name);
        let innermost_callee = if last_is_caller {
            current_scene_name.to_string()
        } else {
            last_name.clone()
        };
        let active_frames = if last_is_caller {
            groups.push((last_name, last_frames));
            vec![self.scene_base_call()]
        } else {
            last_frames
        };
        if groups.is_empty() {
            return Ok(active_frames);
        }

        let caller_names = groups
            .iter()
            .map(|(scene_name, _)| scene_name.clone())
            .collect::<Vec<_>>();
        for (index, (scene_name, mut call_stack)) in groups.into_iter().enumerate() {
            // Frame-action continuations are re-created from the saved
            // frame-action list, not by resuming them as a caller scene.
            // Treating one as a scene frame makes the restored scene return
            // into an animation callback and stop the VM.
            if call_stack.iter().all(|frame| frame.frame_action_proc) {
                continue;
            }
            let Some(scene_no) = self
                .scene_pck_cache
                .as_ref()
                .and_then(|cache| cache.find_scene_no(&scene_name))
            else {
                log::warn!("[SG_SAVELOAD] saved caller scene not found: {scene_name}");
                self.scene_stack.clear();
                return Ok(active_frames);
            };
            let mut stream = self.cached_scene_stream(scene_no)?;
            let mut continuation_pc = call_stack.last().map(|frame| frame.return_pc);
            if continuation_pc == Some(0) {
                let callee_name = caller_names
                    .get(index + 1)
                    .map(String::as_str)
                    .unwrap_or(&innermost_callee);
                let candidates = canonical_farcall_return_pcs(
                    stream.scn,
                    self.cfg.fm_int,
                    self.cfg.fm_str,
                    crate::runtime::forms::codes::elm_value::GLOBAL_FARCALL,
                    |string_id| {
                        stream
                            .get_string(string_id)
                            .ok()
                            .is_some_and(|name| siglus_name_eq(&name, callee_name))
                    },
                );
                if let [(pc, ret_form)] = candidates.as_slice() {
                    continuation_pc = Some(*pc);
                    if let Some(frame) = call_stack.last_mut() {
                        frame.return_pc = *pc;
                        frame.ret_form = *ret_form;
                    }
                    log::warn!(
                        "[SG_SAVELOAD] migrated missing caller continuation: {scene_name} -> {callee_name} at 0x{pc:x}, ret_form={ret_form}"
                    );
                } else if !candidates.is_empty() {
                    log::warn!(
                        "[SG_SAVELOAD] cannot migrate ambiguous caller PC: {scene_name} -> {callee_name} ({}) candidates",
                        candidates.len()
                    );
                }
            }
            let continuation_line = call_stack
                .last()
                .map(|frame| frame.return_line_no)
                .unwrap_or(-1);
            let continuation_ret_form = call_stack
                .last()
                .map(|frame| frame.ret_form)
                .unwrap_or(self.cfg.fm_void);
            let continuation_excall = call_stack
                .last()
                .map(|frame| frame.excall_proc)
                .unwrap_or(false);
            if std::env::var_os("SG_LOAD_TRACE").is_some() {
                eprintln!(
                    "[LOAD_SCENE_RESTORE] caller={scene_name:?} frames={} pc={:?} line={} ret_form={} excall={}",
                    call_stack.len(),
                    continuation_pc.map(|pc| format!("0x{pc:x}")),
                    continuation_line,
                    continuation_ret_form,
                    continuation_excall,
                );
            }
            if let Some(pc) = continuation_pc {
                stream.set_prg_cntr(pc)?;
            }
            let user_cmd_names = stream.scn_cmd_name_map.clone();
            let call_cmd_names = self
                .scene_pck_cache
                .as_ref()
                .expect("scene pck cache initialized")
                .inc_cmd_name_map
                .clone();
            let user_props = self.scene_user_props.remove(&scene_no).unwrap_or_default();
            self.scene_stack.push(SceneExecFrame {
                stream,
                user_cmd_names,
                call_cmd_names,
                int_stack: Vec::new(),
                str_stack: Vec::new(),
                element_points: Vec::new(),
                call_stack,
                gosub_return_stack: Vec::new(),
                user_props,
                current_scene_no: Some(scene_no),
                current_scene_name: Some(scene_name),
                current_line_no: continuation_line,
                ret_form: continuation_ret_form,
                excall_proc: continuation_excall,
                frame_hook_proc: false,
            });
        }
        Ok(active_frames)
    }

    fn write_cpp_proc_record(
        w: &mut crate::original_save::OriginalStreamWriter,
        proc_type: i32,
        element: &[i32],
        option: i32,
    ) {
        w.push_i32(proc_type);
        w.push_element(element);
        w.push_i32(0);
        w.push_i32(0);
        w.push_bool(false);
        w.push_bool(false);
        w.push_bool(false);
        w.push_i32(option);
    }

    fn write_cpp_runtime_proc_stack(&self, w: &mut crate::original_save::OriginalStreamWriter) {
        if let Some(snapshot) = &self.ctx.host_flow_snapshot {
            if let Some((current, stack)) = snapshot.flow.stack.split_last() {
                let write_frame =
                    |w: &mut crate::original_save::OriginalStreamWriter,
                     frame: &runtime::flow::ProcFrame| {
                        if !frame.native_record.is_empty() {
                            // Preserve the complete C_tnm_proc, including typed
                            // arguments and flags; update only host-owned options.
                            let mut bytes = frame.native_record.clone();
                            if frame.ty != runtime::flow::ProcType::Native {
                                let offset = bytes.len() - 4;
                                bytes[offset..].copy_from_slice(&frame.option.to_le_bytes());
                            }
                            w.push_raw(&bytes);
                        } else {
                            // Host-only deadlines/modal state live in SGPF. Never
                            // misrepresent a host frame deadline as native game time.
                            let ty = match frame.ty {
                                runtime::flow::ProcType::TimeWait
                                | runtime::flow::ProcType::SyscomWarning
                                | runtime::flow::ProcType::Native => 0,
                                _ => frame.ty as i32,
                            };
                            Self::write_cpp_proc_record(w, ty, &[], frame.option);
                        }
                    };
                write_frame(w, current);
                w.push_i32(stack.len() as i32);
                for frame in stack {
                    write_frame(w, frame);
                }
                return;
            }
        }
        // Legacy hosts without a flow snapshot still have their precise wait
        // state in SGWL; don't invent a native target for those Rust waits.
        let proc_type = if matches!(self.ctx.last_proc_kind(), runtime::ProcKind::Script) {
            1
        } else {
            0
        };
        Self::write_cpp_proc_record(w, proc_type, &[], 0);
        w.push_i32(0);
    }

    fn read_cpp_proc_record(
        &self,
        rd: &mut crate::original_save::OriginalStreamReader<'_>,
    ) -> Result<Vec<u8>> {
        let original = rd.remaining();
        let _proc_type = rd.i32()?;
        let _element = rd.element()?;
        let _arg_list_id = rd.i32()?;
        let _arg_list: Vec<()> = rd.extend_items(|rd| {
            let _ = self.read_cpp_prop(rd)?;
            Ok(())
        })?;
        let _key_skip_enable_flag = rd.bool()?;
        let _skip_disable_flag = rd.bool()?;
        let _return_value_flag = rd.bool()?;
        let _option = rd.i32()?;
        Ok(original[..original.len() - rd.remaining().len()].to_vec())
    }

    fn cpp_mwnd_element(stage_idx: i64, mwnd_no: Option<usize>) -> Vec<i32> {
        let Some(no) = mwnd_no else {
            return Vec::new();
        };
        let stage_head = match stage_idx {
            0 => crate::runtime::forms::codes::ELM_GLOBAL_BACK,
            2 => crate::runtime::forms::codes::ELM_GLOBAL_NEXT,
            _ => crate::runtime::forms::codes::ELM_GLOBAL_FRONT,
        };
        vec![
            stage_head,
            crate::runtime::forms::codes::ELM_STAGE_MWND,
            crate::runtime::forms::codes::ELM_ARRAY,
            no as i32,
        ]
    }

    fn decode_cpp_mwnd_element(elm: &[i32]) -> Option<(i64, usize)> {
        if elm.len() < 4 {
            return None;
        }
        let stage_idx = if elm[0] == crate::runtime::forms::codes::ELM_GLOBAL_BACK {
            0
        } else if elm[0] == crate::runtime::forms::codes::ELM_GLOBAL_FRONT {
            1
        } else if elm[0] == crate::runtime::forms::codes::ELM_GLOBAL_NEXT {
            2
        } else {
            return None;
        };
        if elm[1] != crate::runtime::forms::codes::ELM_STAGE_MWND {
            return None;
        }
        if elm[2] != crate::runtime::forms::codes::ELM_ARRAY {
            return None;
        }
        if elm[3] < 0 {
            return None;
        }
        Some((stage_idx, elm[3] as usize))
    }

    fn apply_saved_current_mwnd_elements(
        &mut self,
        cur_mwnd: &[i32],
        cur_sel_mwnd: &[i32],
        last_mwnd: &[i32],
    ) {
        self.ctx.globals.current_mwnd_no = None;
        self.ctx.globals.current_sel_mwnd_no = None;
        self.ctx.globals.last_mwnd_no = None;

        if let Some((stage, no)) = Self::decode_cpp_mwnd_element(cur_mwnd) {
            self.ctx.globals.current_mwnd_stage_idx = stage;
            self.ctx.globals.current_mwnd_no = Some(no);
        }
        if let Some((stage, no)) = Self::decode_cpp_mwnd_element(cur_sel_mwnd) {
            self.ctx.globals.current_sel_mwnd_stage_idx = stage;
            self.ctx.globals.current_sel_mwnd_no = Some(no);
        }
        if let Some((stage, no)) = Self::decode_cpp_mwnd_element(last_mwnd) {
            self.ctx.globals.last_mwnd_stage_idx = stage;
            self.ctx.globals.last_mwnd_no = Some(no);
        }
    }

    fn current_local_save_id(&self) -> [u16; 7] {
        let now = crate::platform_time::local_time_fields();
        [
            now.year.clamp(0, u16::MAX as i32) as u16,
            now.month as u16,
            now.day as u16,
            now.hour as u16,
            now.minute as u16,
            now.second as u16,
            now.millisecond as u16,
        ]
    }

    /// Mirror of C++ `C_tnm_eng::save_local()`. Captures the engine snapshot into
    /// `ctx.local_save_snapshot` so subsequent SAVE / QUICK_SAVE / END_SAVE invocations
    /// write the savepoint-time state, not whatever transient menu state happens to be
    /// live when the user picks a slot.
    fn build_local_save_snapshot(&mut self) {
        let _perf = crate::perf_trace::Span::new("save.snapshot");
        // Preserve elapsed OPEN/CLOSE work independently of its template.
        // A native Proc restored and subsequently saved must not restart the
        // whole animation the next time the game is loaded.
        for (form, stage) in &mut self.ctx.globals.stage_forms {
            for (stage_index, mwnds) in &mut stage.mwnd_lists {
                for (index, mwnd) in mwnds.iter_mut().enumerate() {
                    if let Some((opening, ty, duration, elapsed)) = self
                        .ctx
                        .ui
                        .saved_mwnd_animation_work((*form, *stage_index, index))
                    {
                        let work = Some((
                            ty,
                            duration,
                            (mwnd.time as i32).wrapping_sub(elapsed as i32) as i64,
                        ));
                        mwnd.saved_open_anime = if opening { work } else { Some((-1, 0, 0)) };
                        mwnd.saved_close_anime = if opening { Some((-1, 0, 0)) } else { work };
                    }
                }
            }
        }
        let local_stream = self.build_original_local_stream();
        let local_ex_stream = self.build_original_local_ex_stream();
        let snapshot = crate::runtime::LocalSaveSnapshot {
            save_id: self.current_local_save_id(),
            append_dir: self.ctx.globals.append_dir.clone(),
            append_name: self.ctx.globals.append_name.clone(),
            save_scene_title: self.ctx.globals.syscom.current_save_scene_title.clone(),
            save_msg: String::new(),
            save_full_msg: self.ctx.globals.syscom.current_save_full_message.clone(),
            local_stream,
            local_ex_stream,
        };
        self.ctx.local_save_snapshot = Some(snapshot);
    }

    fn backlog_save_settings(&self) -> (usize, usize) {
        // The original engine reads these two values from tnm.ini. AetherKiri
        // games normally ship only Gameexe, so accept both the original
        // Gameexe spellings and explicit environment overrides. Keep a useful
        // in-memory history by default; setting the count to zero restores the
        // stock engine's disabled-backlog-save behavior.
        let gameexe_count = self.ctx.tables.gameexe.as_ref().and_then(|cfg| {
            [
                "#MESSAGE_BACK_SAVE.CNT",
                "MESSAGE_BACK_SAVE.CNT",
                "MSGBK.SAVE_CNT",
            ]
            .iter()
            .find_map(|key| cfg.get_i64(key))
        });
        let count = std::env::var("AETHERKIRI_BACKLOG_SAVE_CNT")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .or(gameexe_count)
            .unwrap_or(256)
            .clamp(0, 10000) as usize;
        let gameexe_interval = self.ctx.tables.gameexe.as_ref().and_then(|cfg| {
            [
                "#MESSAGE_BACK_SAVE.INTERVAL",
                "MESSAGE_BACK_SAVE.INTERVAL",
                "MSGBK.SAVE_INTERVAL",
            ]
            .iter()
            .find_map(|key| cfg.get_i64(key))
        });
        let interval = std::env::var("AETHERKIRI_BACKLOG_SAVE_INTERVAL")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .or(gameexe_interval)
            .unwrap_or(1)
            .max(1) as usize;
        (count, interval)
    }

    fn prune_backlog_saves(&mut self) {
        let (limit, _) = self.backlog_save_settings();
        if limit == 0 {
            self.ctx.backlog_saves.clear();
            return;
        }
        let mut keep = std::collections::HashSet::new();
        if let Some(form_id) =
            (self.ctx.ids.form_global_msgbk != 0).then_some(self.ctx.ids.form_global_msgbk)
        {
            if let Some(state) = self.ctx.globals.msgbk_forms.get(&form_id) {
                for idx in state.ordered_history_indices().into_iter().rev() {
                    let Some(entry) = state.history.get(idx) else {
                        continue;
                    };
                    if entry.save_id_check_flag && entry.save_id != [0; 7] {
                        keep.insert(entry.save_id);
                        if keep.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }
        self.ctx.backlog_saves.retain(|tid, _| keep.contains(tid));
    }

    fn materialize_pending_backlog_save(&mut self) {
        let pending = self.ctx.take_pending_backlog_message();
        if !pending {
            return;
        }
        let (limit, interval) = self.backlog_save_settings();
        let Some(form_id) =
            (self.ctx.ids.form_global_msgbk != 0).then_some(self.ctx.ids.form_global_msgbk)
        else {
            return;
        };

        // C++ increments the message counter only for entries that have not
        // already been checked, then marks the current entry checked even when
        // the local stream is empty. This prevents retrying the same message.
        let (history_index, counter) = {
            let Some(state) = self.ctx.globals.msgbk_forms.get(&form_id) else {
                return;
            };
            (
                state.history_insert_pos,
                self.ctx.globals.script.msg_back_save_cntr,
            )
        };
        let already_checked = self
            .ctx
            .globals
            .msgbk_forms
            .get(&form_id)
            .and_then(|state| state.history.get(history_index))
            .map(|entry| entry.save_id_check_flag)
            .unwrap_or(true);
        if already_checked {
            return;
        }
        self.ctx.globals.script.msg_back_save_cntr = counter.saturating_add(1);

        let snapshot = (limit > 0 && counter.rem_euclid(interval as i64) == 0)
            .then(|| self.ctx.local_save_snapshot.clone())
            .flatten()
            .filter(|snapshot| !snapshot.local_stream.is_empty());
        if let Some(snapshot) = snapshot {
            let tid = snapshot.save_id;
            self.ctx.backlog_saves.insert(tid, snapshot);
            if let Some(state) = self.ctx.globals.msgbk_forms.get_mut(&form_id) {
                if let Some(entry) = state.history.get_mut(history_index) {
                    entry.save_id = tid;
                }
            }
        }
        if let Some(state) = self.ctx.globals.msgbk_forms.get_mut(&form_id) {
            if let Some(entry) = state.history.get_mut(history_index) {
                entry.save_id_check_flag = true;
            }
        }
        self.prune_backlog_saves();
    }

    pub fn restore_backlog_snapshot(&mut self, tid: [u16; 7]) -> Result<bool> {
        let Some(saved) = self.ctx.backlog_saves.get(&tid).cloned() else {
            return Ok(false);
        };
        if saved.local_stream.is_empty() {
            return Ok(false);
        }
        self.preflight_original_local_procs(&saved.local_stream)?;
        self.scene_stack.clear();
        self.scene_user_props.clear();
        self.ctx.begin_runtime_load_apply();
        self.ctx.globals.append_dir = saved.append_dir.clone();
        self.ctx.globals.append_name = saved.append_name.clone();
        self.ctx
            .images
            .set_current_append_dir(saved.append_dir.clone());
        self.ctx
            .movie
            .set_current_append_dir(saved.append_dir.clone());
        self.ctx
            .bgm
            .set_current_append_dir(saved.append_dir.clone());
        let snapshot = self.parse_original_local_stream(&saved.local_stream)?;
        self.parse_original_local_ex_stream(&saved.local_ex_stream)?;
        self.ctx.local_save_snapshot = Some(saved);
        // A backlog load replaces the current save/menu continuation; it must
        // not resurrect the MsgBack UI or use the old host flow snapshot.
        self.ctx.host_flow_snapshot = None;
        self.activate_original_runtime_snapshot(snapshot)?;
        self.prune_backlog_saves();
        Ok(true)
    }

    fn build_original_local_stream(&self) -> Vec<u8> {
        let mut w = crate::original_save::OriginalStreamWriter::new();
        let scene_name = self.current_scene_name.as_deref().unwrap_or("");
        let flag_cnt = self.local_flag_count();
        use crate::runtime::forms::codes;

        w.push_str(scene_name);
        w.push_i32(self.current_line_no);
        w.push_i32(self.stream.get_prg_cntr() as i32);

        self.write_cpp_runtime_proc_stack(&mut w);
        let cur_mwnd = Self::cpp_mwnd_element(
            self.ctx.globals.current_mwnd_stage_idx,
            self.ctx.globals.current_mwnd_no,
        );
        let cur_sel_mwnd = Self::cpp_mwnd_element(
            self.ctx.globals.current_sel_mwnd_stage_idx,
            self.ctx.globals.current_sel_mwnd_no,
        );
        let last_mwnd = Self::cpp_mwnd_element(
            self.ctx.globals.last_mwnd_stage_idx,
            self.ctx.globals.last_mwnd_no,
        );
        w.push_element(&cur_mwnd);
        w.push_element(&cur_sel_mwnd);
        w.push_element(&last_mwnd);
        w.push_str(&self.ctx.globals.syscom.current_save_scene_title);
        let current_full_message = if self.ctx.globals.syscom.current_save_full_message.is_empty() {
            self.ctx.globals.syscom.current_save_message.as_str()
        } else {
            self.ctx.globals.syscom.current_save_full_message.as_str()
        };
        w.push_str(current_full_message);

        let btn_cnt = self.mwnd_waku_btn_count();
        for idx in 0..btn_cnt {
            w.push_bool(
                self.ctx
                    .globals
                    .syscom
                    .mwnd_btn_disable
                    .get(&(idx as i64))
                    .copied()
                    .unwrap_or(false),
            );
        }
        w.push_str(&self.ctx.globals.script.font_name);
        w.push_raw(&self.build_cpp_local_data_pod());

        w.push_i32(self.int_stack.len() as i32);
        for v in &self.int_stack {
            w.push_i32(*v);
        }
        w.push_i32(self.str_stack.len() as i32);
        for s in &self.str_stack {
            w.push_str(s);
        }
        w.push_i32(self.element_points.len() as i32);
        for p in &self.element_points {
            w.push_i32(*p as i32);
        }

        w.push_i32(
            self.ctx
                .globals
                .local_real_time
                .clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        );
        w.push_i32(
            self.ctx
                .globals
                .local_game_time
                .clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        );
        w.push_i32(
            self.ctx
                .globals
                .local_wipe_time
                .clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        );
        self.write_cpp_syscom_menu(&mut w);

        let fog = &self.ctx.globals.fog_global;
        w.push_str(&fog.name);
        Self::write_cpp_int_event_raw(&mut w, &fog.x_event);
        w.push_i32(fog.near as i32);
        w.push_i32(fog.far as i32);

        w.push_fixed_i32_list(self.int_list_by_element(codes::ELM_GLOBAL_A), flag_cnt);
        w.push_fixed_i32_list(self.int_list_by_element(codes::ELM_GLOBAL_B), flag_cnt);
        w.push_fixed_i32_list(self.int_list_by_element(codes::ELM_GLOBAL_C), flag_cnt);
        w.push_fixed_i32_list(self.int_list_by_element(codes::ELM_GLOBAL_D), flag_cnt);
        w.push_fixed_i32_list(self.int_list_by_element(codes::ELM_GLOBAL_E), flag_cnt);
        w.push_fixed_i32_list(self.int_list_by_element(codes::ELM_GLOBAL_F), flag_cnt);
        w.push_fixed_i32_list(self.int_list_by_element(codes::ELM_GLOBAL_X), flag_cnt);
        w.push_fixed_str_list(self.str_list_by_element(codes::ELM_GLOBAL_S), flag_cnt);
        w.push_extend_i32_list(&self.ctx.globals.local_flag_h);
        w.push_extend_i32_list(&self.ctx.globals.local_flag_i);
        w.push_extend_i32_list(&self.ctx.globals.local_flag_j);
        w.push_fixed_str_list(
            self.str_list_by_element(codes::ELM_GLOBAL_NAMAE_LOCAL),
            26 + 26 * 26,
        );

        self.write_cpp_inc_prop_list(&mut w);
        self.write_cpp_current_scene_prop_lists(&mut w);

        let counter_list = self
            .ctx
            .globals
            .counter_lists
            .get(&codes::FORM_GLOBAL_COUNTER)
            .map(Vec::as_slice)
            .unwrap_or_default();
        w.push_fixed_items(counter_list, |w, c| self.write_cpp_counter_param(w, c));

        let frame_action = self
            .ctx
            .globals
            .frame_actions
            .get(&self.ctx.ids.form_global_frame_action)
            .cloned()
            .unwrap_or_default();
        self.write_cpp_frame_action(&mut w, &frame_action);

        let frame_action_ch = self
            .ctx
            .globals
            .frame_action_lists
            .get(&self.ctx.ids.form_global_frame_action_ch)
            .map(Vec::as_slice)
            .unwrap_or_default();
        w.push_fixed_items(frame_action_ch, |w, fa| self.write_cpp_frame_action(w, fa));

        // Original C_elm_g00_buf::save writes the file name for each slot.
        w.push_fixed_items(&self.ctx.globals.g00buf_names, |w, name| {
            w.push_str(name.as_deref().unwrap_or(""))
        });

        let mask_list = self
            .ctx
            .globals
            .mask_lists
            .values()
            .next()
            .map(|m| m.masks.clone())
            .unwrap_or_default();
        w.push_fixed_items(&mask_list, |w, m| {
            Self::write_cpp_int_event_raw(w, &m.x_event);
            Self::write_cpp_int_event_raw(w, &m.y_event);
            w.push_str(m.name.as_deref().unwrap_or(""));
        });

        self.write_cpp_stage(&mut w, 0);
        self.write_cpp_stage(&mut w, 1);
        self.write_cpp_screen(&mut w);
        self.write_cpp_sound(&mut w);

        let pcm_events = self
            .ctx
            .globals
            .pcm_event_lists
            .values()
            .next()
            .cloned()
            .unwrap_or_default();
        w.push_fixed_items(&pcm_events, |w, ev| self.write_cpp_pcm_event(w, ev));

        let editboxes = self
            .ctx
            .globals
            .editbox_lists
            .values()
            .next()
            .map(|e| e.boxes.clone())
            .unwrap_or_default();
        w.push_fixed_items(&editboxes, |w, e| self.write_cpp_editbox(w, e));

        let saved_call_stack = self.flattened_call_stack_for_save();
        w.push_i32(saved_call_stack.len() as i32);
        for frame in &saved_call_stack {
            self.write_cpp_call_frame(&mut w, frame);
        }
        self.write_cpp_msg_back(&mut w);

        w.push_len_bytes(self.ctx.stacked_selection_stream());
        w.push_i32(self.ctx.globals.syscom.inner_save_streams.len() as i32);
        for stream in &self.ctx.globals.syscom.inner_save_streams {
            w.push_len_bytes(stream);
        }
        w.push_i32(self.ctx.globals.syscom.sel_save_ids.len() as i32);
        for tid in &self.ctx.globals.syscom.sel_save_ids {
            w.push_tid(tid);
        }
        // C++ consumes only its known fields in this length-delimited stream.
        // A tagged tail preserves the savepoint's wait rather than the later
        // save-menu wait (local_ex is deliberately refreshed at file-write time).
        self.ctx
            .wait
            .write_save_extension(&mut w, self.ctx.globals.render_frame);
        if let Some(flow) = &self.ctx.host_flow_snapshot {
            flow.write_extension(&mut w, self.ctx.globals.render_frame);
        }
        w.into_inner()
    }

    fn build_original_local_ex_stream(&self) -> Vec<u8> {
        let mut w = crate::original_save::OriginalStreamWriter::new();
        let s = &self.ctx.globals.syscom;
        for i in 0..4 {
            let sw = s.local_extra_switches.get(i).copied().unwrap_or(if i == 0 {
                s.local_extra_switch
            } else {
                runtime::globals::ToggleFeatureState::default()
            });
            w.push_bool(sw.exist);
            w.push_bool(sw.enable);
            w.push_bool(sw.onoff);
        }
        for i in 0..4 {
            let mode = s.local_extra_modes.get(i).copied().unwrap_or(if i == 0 {
                s.local_extra_mode
            } else {
                runtime::globals::ValueFeatureState::default()
            });
            w.push_bool(mode.exist);
            w.push_bool(mode.enable);
            w.push_padding(2);
            w.push_i32(mode.value as i32);
        }
        let out = w.into_inner();
        debug_assert_eq!(out.len(), 44);
        out
    }

    fn parse_original_local_ex_stream(&mut self, local_ex_stream: &[u8]) -> Result<()> {
        if local_ex_stream.len() < 44 {
            return Ok(());
        }
        let mut rd = crate::original_save::OriginalStreamReader::new(local_ex_stream);
        for i in 0..4 {
            self.ctx.globals.syscom.local_extra_switches[i].exist = rd.bool()?;
            self.ctx.globals.syscom.local_extra_switches[i].enable = rd.bool()?;
            self.ctx.globals.syscom.local_extra_switches[i].onoff = rd.bool()?;
        }
        for i in 0..4 {
            self.ctx.globals.syscom.local_extra_modes[i].exist = rd.bool()?;
            self.ctx.globals.syscom.local_extra_modes[i].enable = rd.bool()?;
            rd.skip(2)?;
            self.ctx.globals.syscom.local_extra_modes[i].value = rd.i32()? as i64;
        }
        self.ctx.globals.syscom.local_extra_switch =
            self.ctx.globals.syscom.local_extra_switches[0];
        self.ctx.globals.syscom.local_extra_mode = self.ctx.globals.syscom.local_extra_modes[0];
        Ok(())
    }

    fn parse_original_local_stream(&mut self, local_stream: &[u8]) -> Result<RuntimeDiskSnapshot> {
        let _perf = crate::perf_trace::Span::new("load.local_stream");
        self.preflight_original_local_procs(local_stream)?;
        let mut rd = crate::original_save::OriginalStreamReader::new(local_stream);
        rd.allow_inline_fixed_array_jumps();
        let flag_cnt = self.local_flag_count();
        use crate::runtime::forms::codes;

        let scene_name = rd.string()?;
        let line_no = rd.i32()?;
        let pc = rd.i32()?;

        let current_proc = self.read_cpp_proc_record(&mut rd)?;
        let proc_stack_cnt = rd.i32()?;
        anyhow::ensure!(
            (0..=4096).contains(&proc_stack_cnt),
            "invalid native proc stack size"
        );
        let mut native_procs = Vec::with_capacity(proc_stack_cnt as usize + 1);
        for _ in 0..proc_stack_cnt {
            native_procs.push(self.read_cpp_proc_record(&mut rd)?);
        }
        native_procs.push(current_proc);
        let cur_mwnd = rd.element()?;
        let cur_sel_mwnd = rd.element()?;
        let last_mwnd = rd.element()?;
        self.apply_saved_current_mwnd_elements(&cur_mwnd, &cur_sel_mwnd, &last_mwnd);
        self.ctx.globals.syscom.current_save_scene_title = rd.string()?;
        self.ctx.globals.syscom.current_save_full_message = rd.string()?;
        self.ctx.globals.syscom.current_save_message.clear();

        let btn_cnt = self.mwnd_waku_btn_count();
        self.ctx.globals.syscom.mwnd_btn_disable.clear();
        for idx in 0..btn_cnt {
            if rd.bool()? {
                self.ctx
                    .globals
                    .syscom
                    .mwnd_btn_disable
                    .insert(idx as i64, true);
            }
        }
        self.ctx.globals.script.font_name = rd.string()?;
        self.read_cpp_local_data_pod(&mut rd)?;

        let int_cnt = rd.i32()?.max(0) as usize;
        let mut int_stack = Vec::with_capacity(int_cnt);
        for _ in 0..int_cnt {
            int_stack.push(rd.i32()?);
        }
        let str_cnt = rd.i32()?.max(0) as usize;
        let mut str_stack = Vec::with_capacity(str_cnt);
        for _ in 0..str_cnt {
            str_stack.push(rd.string()?);
        }
        let ep_cnt = rd.i32()?.max(0) as usize;
        let mut element_points = Vec::with_capacity(ep_cnt);
        for _ in 0..ep_cnt {
            element_points.push(rd.i32()?.max(0) as usize);
        }

        self.ctx.globals.local_real_time = rd.i32()? as i64;
        self.ctx.globals.local_game_time = rd.i32()? as i64;
        self.ctx.globals.local_wipe_time = rd.i32()? as i64;
        self.read_cpp_syscom_menu(&mut rd)?;

        let fog_name = rd.string()?;
        let fog_x = Self::read_cpp_int_event_raw(&mut rd)?;
        let fog_near = rd.i32()?;
        let fog_far = rd.i32()?;
        self.ctx.globals.fog_global.name = fog_name;
        self.ctx.globals.fog_global.enabled = !self.ctx.globals.fog_global.name.is_empty();
        self.ctx.globals.fog_global.texture_image_id = None;
        if self.ctx.globals.fog_global.enabled {
            match self
                .ctx
                .images
                .load_g00(&self.ctx.globals.fog_global.name, 0)
            {
                Ok(id) => self.ctx.globals.fog_global.texture_image_id = Some(id),
                Err(e) => log::error!(
                    "load_local fog texture '{}' failed: {e}",
                    self.ctx.globals.fog_global.name
                ),
            }
        }
        self.ctx.globals.fog_global.x_event = fog_x;
        self.ctx.globals.fog_global.scroll_x =
            self.ctx.globals.fog_global.x_event.get_total_value() as f32;
        self.ctx.globals.fog_global.near = fog_near as f32;
        self.ctx.globals.fog_global.far = fog_far as f32;

        let a = rd.fixed_i32_list()?;
        let b = rd.fixed_i32_list()?;
        let c = rd.fixed_i32_list()?;
        let d = rd.fixed_i32_list()?;
        let e = rd.fixed_i32_list()?;
        let f = rd.fixed_i32_list()?;
        let x = rd.fixed_i32_list()?;
        let s = rd.fixed_str_list()?;
        let h = rd.extend_i32_list()?;
        let i = rd.extend_i32_list()?;
        let j = rd.extend_i32_list()?;
        let namae_local = rd.fixed_str_list()?;
        self.ctx
            .globals
            .int_lists
            .insert(codes::ELM_GLOBAL_A as u32, resize_i64_vec(a, flag_cnt));
        self.ctx
            .globals
            .int_lists
            .insert(codes::ELM_GLOBAL_B as u32, resize_i64_vec(b, flag_cnt));
        self.ctx
            .globals
            .int_lists
            .insert(codes::ELM_GLOBAL_C as u32, resize_i64_vec(c, flag_cnt));
        self.ctx
            .globals
            .int_lists
            .insert(codes::ELM_GLOBAL_D as u32, resize_i64_vec(d, flag_cnt));
        self.ctx
            .globals
            .int_lists
            .insert(codes::ELM_GLOBAL_E as u32, resize_i64_vec(e, flag_cnt));
        self.ctx
            .globals
            .int_lists
            .insert(codes::ELM_GLOBAL_F as u32, resize_i64_vec(f, flag_cnt));
        self.ctx
            .globals
            .int_lists
            .insert(codes::ELM_GLOBAL_X as u32, resize_i64_vec(x, flag_cnt));
        self.ctx
            .globals
            .str_lists
            .insert(codes::ELM_GLOBAL_S as u32, resize_string_vec(s, flag_cnt));
        self.ctx.globals.local_flag_h = h;
        self.ctx.globals.local_flag_i = i;
        self.ctx.globals.local_flag_j = j;
        self.ctx.globals.str_lists.insert(
            codes::ELM_GLOBAL_NAMAE_LOCAL as u32,
            resize_string_vec(namae_local, 26 + 26 * 26),
        );

        let call_stack = self.parse_cpp_tail_state(&mut rd, &scene_name)?;
        let has_wait_extension = self
            .ctx
            .wait
            .read_save_extension(&mut rd, self.ctx.globals.render_frame)?;
        self.ctx.host_flow_snapshot = runtime::flow::HostFlowSnapshot::read_extension(
            &mut rd,
            self.ctx.globals.render_frame,
        )?;
        if self.ctx.host_flow_snapshot.is_none() && !has_wait_extension {
            self.ctx.host_flow_snapshot = Self::native_proc_flow(native_procs)?;
        }

        Ok(RuntimeDiskSnapshot {
            scene_name,
            scene_no: -1,
            line_no,
            pc,
            int_stack,
            str_stack,
            element_points,
            call_stack,
        })
    }

    fn save_load_trace_enabled() -> bool {
        crate::perf_flags::is_set("SG_SAVELOAD_TRACE")
    }

    fn perform_runtime_save_request(&mut self, req: RuntimeSaveRequest) -> Result<bool> {
        if req.kind == RuntimeSaveKind::Inner {
            // C++ `tnm_saveload_proc_create_inner_save` copies the current
            // `m_local_save` into the inner-save slot. It must not reserialize the
            // live runtime (which may be the save/load menu).
            let Some(snapshot) = self.ctx.local_save_snapshot.as_ref() else {
                log::error!(
                    "[SG_SAVELOAD] inner save dropped idx={}: no local_save snapshot",
                    req.index
                );
                return Ok(false);
            };
            if Self::save_load_trace_enabled() {
                eprintln!("[SG_SAVELOAD_TRACE][VM] save inner idx={}", req.index);
            }
            if self.ctx.globals.syscom.inner_save_streams.len() <= req.index {
                self.ctx
                    .globals
                    .syscom
                    .inner_save_streams
                    .resize_with(req.index + 1, Vec::new);
            }
            self.ctx.globals.syscom.inner_save_streams[req.index] = snapshot.local_stream.clone();
            self.ctx.globals.syscom.inner_save_exists = true;
            return Ok(true);
        }

        // Normal / quick / end save mirror C++ `tnm_save_local_on_file`: bail out when
        // there is no snapshot (equivalent to `m_local_save.save_stream.empty()`).
        // Without this, picking a slot in the save menu would otherwise serialize the
        // menu itself - the bug we're fixing.
        if self.ctx.local_save_snapshot.is_none() {
            self.ctx.platform.log.write(format_args!(
                "save skipped kind={:?} slot={} reason=no savepoint",
                req.kind, req.index
            ));
            log::error!(
                "[SG_SAVELOAD] save dropped (kind={:?} idx={}): no local_save snapshot. \
                 SAVEPOINT has not fired in the current message block - either the script \
                 set dont_set_save_point or auto-SAVEPOINT wasn't reached yet. No file written.",
                req.kind,
                req.index
            );
            if req.kind == RuntimeSaveKind::Normal {
                crate::runtime::forms::syscom::free_runtime_save_thumb_capture(
                    &mut self.ctx,
                    crate::runtime::forms::syscom::CAPTURE_PRIOR_SAVE,
                );
            }
            return Ok(false);
        }

        // Refresh local_ex_stream from the live runtime; mirrors C++ `save_local_ex()`
        // being called inside `tnm_save_local_on_file` right before writing.
        let started = crate::platform_time::Instant::now();
        let refreshed_ex = self.build_original_local_ex_stream();
        if let Some(snapshot) = self.ctx.local_save_snapshot.as_mut() {
            snapshot.local_ex_stream = refreshed_ex;
        }

        let slot = self.ensure_runtime_slot_for_save(req);
        let Some(path) = self.runtime_save_file_path(req.kind, req.index) else {
            if req.kind == RuntimeSaveKind::Normal {
                crate::runtime::forms::syscom::free_runtime_save_thumb_capture(
                    &mut self.ctx,
                    crate::runtime::forms::syscom::CAPTURE_PRIOR_SAVE,
                );
            }
            return Ok(false);
        };
        if Self::save_load_trace_enabled() {
            eprintln!(
                "[SG_SAVELOAD_TRACE][VM] save begin kind={:?} idx={} path={} file_exists_before={}",
                req.kind,
                req.index,
                path.display(),
                crate::resource::game_file_exists(&path)
            );
        }
        let snapshot = self
            .ctx
            .local_save_snapshot
            .as_ref()
            .expect("snapshot presence checked above");
        let env = crate::original_save::OriginalLocalSaveEnvelope {
            save_id: snapshot.save_id,
            append_dir: snapshot.append_dir.clone(),
            append_name: snapshot.append_name.clone(),
            title: snapshot.save_scene_title.clone(),
            message: snapshot.save_msg.clone(),
            full_message: snapshot.save_full_msg.clone(),
            local_stream: snapshot.local_stream.clone(),
            local_ex_stream: snapshot.local_ex_stream.clone(),
            sel_saves: self.ctx.selection_saves.clone(),
        };
        if let Err(err) = crate::original_save::write_local_save_file(&path, &slot, &env) {
            if req.kind == RuntimeSaveKind::Normal {
                crate::runtime::forms::syscom::free_runtime_save_thumb_capture(
                    &mut self.ctx,
                    crate::runtime::forms::syscom::CAPTURE_PRIOR_SAVE,
                );
            }
            return Err(err);
        }
        crate::runtime::forms::syscom::write_global_save(&self.ctx);
        if Self::save_load_trace_enabled() {
            eprintln!(
                "[SG_SAVELOAD_TRACE][VM] save written kind={:?} idx={} path={} bytes={}",
                req.kind,
                req.index,
                path.display(),
                crate::resource::game_file_len(&path).unwrap_or(0)
            );
        }
        if let Some(saved_slot) = crate::original_save::read_slot_from_path(&path) {
            match req.kind {
                RuntimeSaveKind::Normal => {
                    if self.ctx.globals.syscom.save_slots.len() <= req.index {
                        self.ctx
                            .globals
                            .syscom
                            .save_slots
                            .resize_with(req.index + 1, Default::default);
                    }
                    self.ctx.globals.syscom.save_slots[req.index] = saved_slot;
                }
                RuntimeSaveKind::Quick => {
                    if self.ctx.globals.syscom.quick_save_slots.len() <= req.index {
                        self.ctx
                            .globals
                            .syscom
                            .quick_save_slots
                            .resize_with(req.index + 1, Default::default);
                    }
                    self.ctx.globals.syscom.quick_save_slots[req.index] = saved_slot;
                }
                RuntimeSaveKind::End => {
                    self.ctx.globals.syscom.end_save_exists = true;
                }
                RuntimeSaveKind::Inner => {}
            }
        }
        if let Some(save_kind) = Self::save_kind_to_original(req.kind) {
            let save_no = crate::original_save::original_save_no(
                self.configured_runtime_save_count(false),
                self.configured_runtime_save_count(true),
                save_kind,
                req.index,
            );
            if Self::save_load_trace_enabled() {
                eprintln!(
                    "[SG_SAVELOAD_TRACE][VM] save thumb write kind={:?} idx={} original_save_no={}",
                    req.kind, req.index, save_no
                );
            }
            crate::runtime::forms::syscom::write_runtime_slot_thumb(&mut self.ctx, save_no);
        }
        if req.kind == RuntimeSaveKind::Normal {
            crate::runtime::forms::syscom::free_runtime_save_thumb_capture(
                &mut self.ctx,
                crate::runtime::forms::syscom::CAPTURE_PRIOR_SAVE,
            );
        }
        self.ctx.platform.log.write(format_args!(
            "save written kind={:?} slot={} file={} elapsed_ms={:.2}",
            req.kind,
            req.index,
            path.display(),
            started.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(true)
    }

    fn perform_runtime_load_request(&mut self, req: RuntimeLoadRequest) -> Result<()> {
        let started = crate::platform_time::Instant::now();
        if Self::save_load_trace_enabled() {
            eprintln!(
                "[SG_SAVELOAD_TRACE][VM] load begin kind={:?} idx={}",
                req.kind, req.index
            );
        }
        struct LoadedEnvelopeMeta {
            save_id: [u16; 7],
            append_dir: String,
            append_name: String,
            title: String,
            message: String,
            full_message: String,
            sel_saves: Vec<crate::original_save::OriginalLocalSaveEnvelope>,
        }
        let (local_stream, local_ex_stream, loaded_meta) = if req.kind == RuntimeSaveKind::Inner {
            let Some(stream) = self
                .ctx
                .globals
                .syscom
                .inner_save_streams
                .get(req.index)
                .cloned()
            else {
                return Ok(());
            };
            (stream, Vec::new(), None)
        } else {
            let Some(path) = self.runtime_save_file_path(req.kind, req.index) else {
                return Ok(());
            };
            if Self::save_load_trace_enabled() {
                eprintln!(
                    "[SG_SAVELOAD_TRACE][VM] load read kind={:?} idx={} path={} file_exists={}",
                    req.kind,
                    req.index,
                    path.display(),
                    crate::resource::game_file_exists(&path)
                );
            }
            let (_header, env) = {
                let _perf = crate::perf_trace::Span::new("load.save_file");
                crate::original_save::read_local_save_file(&path)?
            };
            let meta = LoadedEnvelopeMeta {
                save_id: env.save_id,
                append_dir: env.append_dir.clone(),
                append_name: env.append_name.clone(),
                title: env.title.clone(),
                message: env.message.clone(),
                full_message: env.full_message.clone(),
                sel_saves: env.sel_saves.clone(),
            };
            (env.local_stream, env.local_ex_stream, Some(meta))
        };
        // Do this before changing append paths or clearing the live scene,
        // not on the first host tick after a partially applied native load.
        if let Err(error) = self.preflight_original_local_procs(&local_stream) {
            self.report_unavailable_load(&error.to_string());
            return Ok(());
        }
        if let Some(meta) = loaded_meta.as_ref() {
            let append_dir = meta.append_dir.clone();
            let append_name = meta.append_name.clone();
            self.ctx.globals.append_dir = append_dir.clone();
            self.ctx.globals.append_name = append_name;
            self.ctx.images.set_current_append_dir(append_dir.clone());
            self.ctx.movie.set_current_append_dir(append_dir.clone());
            self.ctx.bgm.set_current_append_dir(append_dir);
        }
        // VM-side equivalent of C++ `tnm_finish_local`: drop excall frames, sel
        // points, and the stale save point. The loaded scene re-establishes its
        // own context; without this, when the loaded scene eventually issues a
        // RETURN we'd pop back into the orphaned save/load menu excall frame.
        self.scene_stack.clear();
        self.scene_user_props.clear();
        self.ctx.local_save_snapshot = None;
        self.ctx.begin_runtime_load_apply();
        if std::env::var_os("SG_LOAD_TRACE").is_some() {
            let g1000 = self
                .ctx
                .globals
                .int_lists
                .get(&(crate::runtime::forms::codes::ELM_GLOBAL_G as u32))
                .and_then(|g| g.get(1000))
                .copied();
            eprintln!(
                "[LOAD_DUMP] scene={:?} stage_forms={} frame_actions={} wipe={:?} g1000={g1000:?}",
                self.current_scene_name,
                self.ctx.globals.stage_forms.len(),
                self.ctx.globals.frame_actions.len(),
                self.ctx.globals.wipe.is_some()
            );
        }
        let snapshot = match self.parse_original_local_stream(&local_stream) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // A save written by the native engine may use a stream layout
                // this reader does not know yet. Report it instead of letting
                // the error abort the host tick loop with a blank frame.
                self.report_unavailable_load(&format!("{error:#}"));
                return Ok(());
            }
        };
        self.parse_original_local_ex_stream(&local_ex_stream)?;
        // Mirror C++ `tnm_load_local_on_file` + tail of `load_local`: re-populate
        // `m_local_save` so the loaded scene can SAVE without first taking another
        // SAVEPOINT. C++ clears save_msg and copies save_full_msg = cur_full_message
        // after load_local; do the same here.
        if let Some(meta) = loaded_meta {
            self.ctx.selection_saves = meta.sel_saves;
            self.ctx.local_save_snapshot = Some(crate::runtime::LocalSaveSnapshot {
                save_id: meta.save_id,
                append_dir: meta.append_dir,
                append_name: meta.append_name,
                save_scene_title: meta.title,
                save_msg: String::new(),
                save_full_msg: self.ctx.globals.syscom.current_save_full_message.clone(),
                local_stream: local_stream.clone(),
                local_ex_stream: local_ex_stream.clone(),
            });
            // The header text from the loaded file (which represents the last
            // append'd-message state) takes precedence over what's left in
            // current_save_message after parse, so subsequent saves echo what the
            // user actually saw last.
            let snap = self.ctx.local_save_snapshot.as_ref().unwrap();
            self.ctx.globals.syscom.current_save_scene_title = snap.save_scene_title.clone();
        }
        if snapshot.scene_name.is_empty() {
            log::error!(
                "[SG_SAVELOAD] aborting load (kind={:?} idx={}): saved snapshot has empty scene_name. \
                 This save file is unusable; please delete it.",
                req.kind,
                req.index
            );
            return Ok(());
        }
        self.activate_original_runtime_snapshot(snapshot)?;
        self.ctx.platform.log.write(format_args!(
            "save loaded kind={:?} slot={} scene={:?} line={} elapsed_ms={:.2}",
            req.kind,
            req.index,
            self.current_scene_name,
            self.current_line_no,
            started.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(())
    }

    fn activate_original_runtime_snapshot(&mut self, snapshot: RuntimeDiskSnapshot) -> Result<()> {
        anyhow::ensure!(
            !snapshot.scene_name.is_empty(),
            "saved snapshot has no scene name"
        );
        let (mut stream, scene_no) = self.load_scene_stream(&snapshot.scene_name, 0)?;
        stream.set_prg_cntr(snapshot.pc.max(0) as usize)?;
        self.ctx.prune_selection_saves();
        let active_call_stack =
            self.restore_saved_scene_stack(snapshot.call_stack, &snapshot.scene_name)?;
        self.stream = stream;
        self.int_stack = snapshot.int_stack;
        self.str_stack = snapshot.str_stack;
        self.element_points = snapshot.element_points;
        self.call_stack = active_call_stack;
        if self.call_stack.is_empty() {
            self.call_stack.push(self.scene_base_call());
        }
        self.gosub_return_stack.clear();
        self.current_scene_no = if snapshot.scene_no >= 0 {
            Some(snapshot.scene_no as usize)
        } else {
            Some(scene_no)
        };
        self.current_scene_name = Some(snapshot.scene_name);
        self.current_line_no = snapshot.line_no;
        self.ctx.current_scene_no = self.current_scene_no.map(|v| v as i64);
        self.ctx.current_scene_name = self.current_scene_name.clone();
        self.ctx.current_line_no = self.current_line_no as i64;
        self.halted = false;
        self.delayed_ret_form = None;
        // C++ `C_elm_stage::load` / `C_elm_mwnd::load` end by calling each
        // object's `restruct_type()` to rebuild type-specific runtime resources.
        // Rust's sprite, image, movie, weather and mesh handles are not stored in
        // the save stream, so rebuild them recursively before resuming the script.
        self.restore_runtime_bindings_after_load();
        self.ctx.mark_runtime_load_completed();
        Ok(())
    }

    /// Rebuild every loaded object's type-specific runtime backend, including
    /// top-level stage objects, message-window embedded objects and descendants.
    /// This is the Rust equivalent of the `restruct_type()` tail in
    /// `C_elm_object::load`; E-mote recreates its player and replays the saved
    /// timelines, while unsaved capture pixels cannot be reconstructed.
    fn restore_runtime_bindings_after_load(&mut self) {
        let _perf = crate::perf_trace::Span::new("load.stage_backends");
        // C++ C_elm_object::load() always finishes with restruct_type().
        // Remove each form from globals while rebuilding so the backend helper
        // can mutably access the complete CommandContext without aliasing the map.
        let form_ids: Vec<u32> = self.ctx.globals.stage_forms.keys().copied().collect();
        for form_id in form_ids {
            let Some(mut stage_form) = self.ctx.globals.stage_forms.remove(&form_id) else {
                continue;
            };
            crate::runtime::forms::stage::restore_stage_form_backends_after_load(
                &mut self.ctx,
                &mut stage_form,
            );
            self.ctx.globals.stage_forms.insert(form_id, stage_form);
        }
    }

    /// Complete the original exit save without executing another script command.
    /// Use the SAVEPOINT snapshot and the existing thumbnail-priority path,
    /// including a deferred automatic SAVEPOINT, rather than saving the exit UI.
    pub fn save_before_exit(&mut self) -> Result<()> {
        if crate::runtime::forms::syscom::request_end_save(&mut self.ctx) {
            self.drain_runtime_save_load_requests()?;
        }
        Ok(())
    }

    fn drain_runtime_save_load_requests(&mut self) -> Result<()> {
        if self.ctx.take_pending_backlog_clear() {
            self.ctx.backlog_saves.clear();
        }
        // Auto SAVEPOINT must fire before any pending save in the same command
        // batch, so a SAVE issued from the script's first frame after a message
        // block start still has a snapshot to write.
        if self.ctx.take_pending_auto_savepoint() {
            self.build_local_save_snapshot();
        }
        self.materialize_pending_backlog_save();
        if let Some(req) = self.ctx.take_runtime_save_request() {
            self.perform_runtime_save_request(req)?;
        }
        if let Some(req) = self.ctx.take_runtime_load_request() {
            self.perform_runtime_load_request(req)?;
        }
        Ok(())
    }

    fn exec_return(&mut self, args: Vec<Value>) -> Result<bool> {
        // Pop callee frame.
        let Some(callee) = self.call_stack.pop() else {
            return Ok(false);
        };

        // Return info is stored on the caller frame .
        let caller = match self.call_stack.last_mut() {
            Some(f) => f,
            None => {
                // No caller: treat as end.
                return Ok(false);
            }
        };

        // C++ `tnm_scene_proc_gosub` persists the continuation on the caller
        // call frame (`save_call`), then `load_call` restores that caller.
        // Frame-action/user-command inline calls may run nested gosubs while a
        // script gosub is waiting, so the authoritative continuation must be
        // the caller frame here rather than any callee-local scratch state.
        let return_pc = caller.return_pc;
        let ret_form = caller.ret_form;
        if crate::perf_flags::is_set("SIGLUS_TRACE_CALL_RETURN_PC") {
            eprintln!(
                "[SG_CALL_PC] return depth={} pc=0x{:x} ret_form={} override={:?} args={:?}",
                self.call_stack.len() + 1,
                return_pc,
                ret_form,
                callee.return_override,
                args
            );
        }
        self.stream.set_prg_cntr(return_pc)?;

        match ret_form {
            f if f == self.cfg.fm_int => {
                let v = args.get(0).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                self.push_int(v);
            }
            f if f == self.cfg.fm_str => {
                let s = args
                    .get(0)
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .unwrap_or_default();
                self.push_str(s);
            }
            _ => {
                // Ignore.
            }
        }

        if callee.excall_proc {
            self.mark_excall_script_proc_pop_requested();
        }

        Ok(callee.frame_action_proc)
    }

    fn scene_base_call(&self) -> CallFrame {
        self.make_call_frame(self.cfg.fm_void, false, false, 0, None)
    }

    fn load_scene_stream(
        &mut self,
        scene_name: &str,
        z_no: i32,
    ) -> Result<(SceneStream<'a>, usize)> {
        self.ensure_scene_pck_cache()?;
        let scene_no = self
            .scene_pck_cache
            .as_ref()
            .expect("scene pck cache initialized")
            .find_scene_no(scene_name)
            .ok_or_else(|| anyhow!("scene not found: {}", scene_name))?;
        let mut stream = self.cached_scene_stream(scene_no)?;
        self.sg_omv_trace(format!(
            "load_scene_stream resolved target={} scene_no={} z={} initial_pc=0x{:x} scn_len=0x{:x}",
            scene_name,
            scene_no,
            z_no,
            stream.get_prg_cntr(),
            stream.scn.len()
        ));
        self.call_cmd_names = self
            .scene_pck_cache
            .as_ref()
            .expect("scene pck cache initialized")
            .inc_cmd_name_map
            .clone();
        self.user_cmd_names = stream.scn_cmd_name_map.clone();
        match stream.jump_to_z_label(z_no.max(0) as usize) {
            Ok(()) => {
                self.sg_omv_trace(format!(
                    "load_scene_stream entered target={} scene_no={} z={} target_pc=0x{:x} user_cmd_cnt={} call_cmd_cnt={}",
                    scene_name,
                    scene_no,
                    z_no,
                    stream.get_prg_cntr(),
                    stream.scn_cmd_name_map.len(),
                    self.call_cmd_names.len()
                ));
            }
            Err(e) => {
                self.sg_omv_trace(format!(
                    "load_scene_stream failed target={} scene_no={} z={} error={}",
                    scene_name, scene_no, z_no, e
                ));
                return Err(e);
            }
        }
        Ok((stream, scene_no))
    }

    /// Test-harness entry: identical to the title menu's new-game jump
    /// (jump("00_シナリオフロー") at _titlemenu line 1835).
    pub fn jump_to_scene_name_for_test(&mut self, scene_name: &str) -> Result<()> {
        self.jump_to_scene_name(scene_name, 0)
    }

    /// Test-harness entry: build the local-save snapshot on demand (what the
    /// auto-SAVEPOINT does at a message-block start).
    pub fn build_local_save_snapshot_for_test(&mut self) {
        self.build_local_save_snapshot();
    }

    /// Test-harness entry: current message window text head (for repeat
    /// detection in the load acceptance harness).
    pub fn mwnd_text_head_for_test(&self) -> String {
        self.ctx.ui.mwnd_text_head().chars().take(18).collect()
    }

    /// Test-harness entry: parse a local save file and dump the restored
    /// stage state without touching the live scene stream.
    pub fn inspect_local_save_for_test(&mut self, path: &std::path::Path) -> String {
        let env = match crate::original_save::read_local_save_file(path) {
            Ok((_h, env)) => env,
            Err(e) => return format!("read failed: {e:#}"),
        };
        match self.parse_original_local_stream(&env.local_stream) {
            Ok(_snap) => {
                let ctx_ids = &self.ctx.ids;
                let (obj_disp_id, obj_x_id, obj_y_id) =
                    (ctx_ids.obj_disp, ctx_ids.obj_x, ctx_ids.obj_y);
                let mut out = String::new();
                for (fid, st) in &self.ctx.globals.stage_forms {
                    for (sidx, list) in &st.object_lists {
                        let used: Vec<String> = list
                            .iter()
                            .enumerate()
                            .filter(|(_, o)| o.used)
                            .map(|(i, o)| {
                                format!(
                                    "[{}]{:?}file={:?}children={} disp={} x={} y={} order=({},{}) layer={} src_clip_use={} src=({},{},{},{}) dst_clip_use={} w={} h={}",
                                    i,
                                    o.object_type,
                                    o.file_name,
                                    o.runtime.child_objects.len(),
                                    o.lookup_int_prop(&ctx_ids, obj_disp_id).unwrap_or(-1),
                                    o.lookup_int_prop(&ctx_ids, obj_x_id).unwrap_or(-1),
                                    o.lookup_int_prop(&ctx_ids, obj_y_id).unwrap_or(-1),
                                    o.base.order, o.base.layer,
                                    o.base.layer,
                                    o.base.src_clip_use,
                                    o.runtime.prop_events.src_clip_left.get_total_value(),
                                    o.runtime.prop_events.src_clip_top.get_total_value(),
                                    o.runtime.prop_events.src_clip_right.get_total_value(),
                                    o.runtime.prop_events.src_clip_bottom.get_total_value(),
                                    o.base.clip_use,
                                    o.base.wipe_copy, o.base.wipe_erase
                                )
                            })
                            .collect();
                        if !used.is_empty() {
                            out.push_str(&format!(" form{fid}/s{sidx}: {}", used.join(" ")));
                        }
                    }
                }
                if out.is_empty() {
                    out.push_str(" (no used stage objects restored)");
                }
                let sc = &self.ctx.globals.script;
                let sy = &self.ctx.globals.syscom;
                out.push_str(&format!(
                    " FLAGS auto={} auto_min={} speed={} nowait={} skip_dis={} ctrl_dis={} not_skip_click={} not_stop_skip={} touch_dis={} btn_dis_all={} unrd={} async={} multi={}",
                    sc.auto_mode_flag, sc.auto_mode_min_wait, sc.msg_speed, sc.msg_nowait,
                    sc.skip_disable, sc.ctrl_disable, sc.not_skip_msg_by_click,
                    sc.not_stop_skip_by_click, self.ctx.globals.syscom.mwnd_btn_touch_disable,
                    self.ctx.globals.syscom.mwnd_btn_disable_all, sc.skip_unread_message,
                    sc.async_msg_mode, sc.multi_msg_mode
                ));
                for (fid, list) in &self.ctx.globals.editbox_lists {
                    for (idx, eb) in list.boxes.iter().enumerate() {
                        if eb.created {
                            out.push_str(&format!(
                                " editbox{fid}/{idx}: created visible={} text={:?}",
                                eb.visible, eb.text
                            ));
                        }
                    }
                }
                out
            }
            Err(e) => format!("parse failed: {e:#}"),
        }
    }

    fn jump_to_scene_name(&mut self, scene_name: &str, z_no: i32) -> Result<()> {
        // Leaving a title/menu scene (new game, continue, extra menus)
        // persists the global data, matching the original's
        // tnm_syscom_restart_from_start() -> tnm_save_global_on_file().
        if let Some(cur) = self.current_scene_name.as_deref() {
            if cur.starts_with("_titlemenu") || cur.starts_with("_menu") {
                crate::runtime::forms::syscom::write_global_save(&self.ctx);
            }
        }
        self.sg_omv_trace(format!("scene_jump target={} z={}", scene_name, z_no));
        let (stream, scene_no) = self.load_scene_stream(scene_name, z_no)?;
        self.stash_current_scene_user_props();
        self.stream = stream;
        self.current_scene_no = Some(scene_no);
        self.activate_scene_user_prop_scope(scene_no);
        self.current_scene_name = Some(scene_name.to_string());
        self.current_line_no = -1;
        self.ctx.current_scene_no = Some(scene_no as i64);
        self.ctx.current_scene_name = Some(scene_name.to_string());
        self.ctx.current_line_no = -1;
        self.sg_omv_trace(format!(
            "scene_jump_entered target={} scene_no={} z={} pc=0x{:x}",
            scene_name,
            scene_no,
            z_no,
            self.stream.get_prg_cntr()
        ));
        Ok(())
    }

    fn farcall_scene_name_ex(
        &mut self,
        scene_name: &str,
        z_no: i32,
        ret_form: i32,
        ex_call_proc: bool,
        scratch_source_args: &[Value],
    ) -> Result<()> {
        self.sg_omv_trace(format!(
            "scene_farcall target={} z={} ret_form={} ex_call_proc={} scratch_argc={}",
            scene_name,
            z_no,
            ret_form,
            ex_call_proc,
            scratch_source_args.len()
        ));
        self.trace_cf_branch_farcall(
            self.stream.get_prg_cntr(),
            scene_name,
            z_no,
            ret_form,
            ex_call_proc,
            scratch_source_args,
        );
        if (scene_name == "sys20_adv00" && matches!(z_no, 10 | 13 | 17))
            || (scene_name == "sys20_adv01" && z_no == 0)
        {
            let args_dbg = scratch_source_args
                .iter()
                .map(|v| format!("{v:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            self.sg_cgm_coord_trace(format!(
                "farcall target={} z={} ret_form={} ex_call_proc={} argc={} args=[{}]",
                scene_name,
                z_no,
                ret_form,
                ex_call_proc,
                scratch_source_args.len(),
                args_dbg
            ));
        }
        let saved = SceneExecFrame {
            stream: self.stream.clone(),
            user_cmd_names: self.user_cmd_names.clone(),
            call_cmd_names: self.call_cmd_names.clone(),
            int_stack: std::mem::take(&mut self.int_stack),
            str_stack: std::mem::take(&mut self.str_stack),
            element_points: std::mem::take(&mut self.element_points),
            call_stack: std::mem::take(&mut self.call_stack),
            gosub_return_stack: std::mem::take(&mut self.gosub_return_stack),
            user_props: self.enter_cross_scene_user_prop_scope(),
            current_scene_no: self.current_scene_no,
            current_scene_name: self.current_scene_name.clone(),
            current_line_no: self.current_line_no,
            ret_form,
            excall_proc: ex_call_proc,
            frame_hook_proc: false,
        };
        self.scene_stack.push(saved);
        let (stream, scene_no) = match self.load_scene_stream(scene_name, z_no) {
            Ok(target) => target,
            Err(error) => {
                let caller = self.scene_stack.last_mut().expect("new farcall");
                caller.excall_proc = false;
                caller.ret_form = self.cfg.fm_void;
                self.return_from_scene(Vec::new())?;
                return Err(error);
            }
        };
        self.stream = stream;
        let scratch_args = self.call_scratch_from_args(scratch_source_args);
        self.call_stack.push(self.make_call_frame(
            self.cfg.fm_void,
            false,
            false,
            scratch_source_args.len(),
            Some(scratch_args),
        ));
        self.current_scene_no = Some(scene_no);
        self.activate_scene_user_prop_scope(scene_no);
        self.current_scene_name = Some(scene_name.to_string());
        self.current_line_no = -1;
        self.ctx.current_scene_no = Some(scene_no as i64);
        self.ctx.current_scene_name = Some(scene_name.to_string());
        self.ctx.current_line_no = -1;
        self.sg_omv_trace(format!(
            "scene_farcall_entered target={} scene_no={} z={} pc=0x{:x} call_depth={} scene_stack={}",
            scene_name,
            scene_no,
            z_no,
            self.stream.get_prg_cntr(),
            self.call_stack.len(),
            self.scene_stack.len()
        ));
        if ex_call_proc {
            self.mark_excall_script_proc_requested();
        }
        Ok(())
    }

    fn return_from_scene(&mut self, args: Vec<Value>) -> Result<bool> {
        let Some(saved) = self.scene_stack.pop() else {
            return Ok(false);
        };
        self.sg_omv_trace(format!(
            "scene_return restore_scene={:?} restore_line={} ret_form={} args={:?}",
            saved.current_scene_name, saved.current_line_no, saved.ret_form, args
        ));
        self.stream = saved.stream;
        self.int_stack = saved.int_stack;
        self.str_stack = saved.str_stack;
        self.element_points = saved.element_points;
        self.call_stack = saved.call_stack;
        self.gosub_return_stack = saved.gosub_return_stack;
        self.restore_cross_scene_user_prop_scope(saved.user_props);
        self.current_scene_no = saved.current_scene_no;
        if let Some(scene_no) = self.current_scene_no {
            self.activate_scene_user_prop_scope(scene_no);
        }
        self.current_scene_name = saved.current_scene_name;
        self.current_line_no = saved.current_line_no;
        self.ctx.current_scene_no = self.current_scene_no.map(|v| v as i64);
        self.ctx.current_scene_name = self.current_scene_name.clone();
        self.ctx.current_line_no = self.current_line_no as i64;
        self.user_cmd_names = saved.user_cmd_names;
        self.call_cmd_names = saved.call_cmd_names;
        let was_excall_proc = saved.excall_proc;

        match saved.ret_form {
            f if f == self.cfg.fm_int || f == self.cfg.fm_label => {
                let v = args.first().and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                self.push_int(v);
            }
            f if f == self.cfg.fm_str => {
                let s = args
                    .first()
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .unwrap_or_default();
                self.push_str(s);
            }
            _ => {}
        }
        if was_excall_proc {
            self.mark_excall_script_proc_pop_requested();
        } else if saved.frame_hook_proc {
            self.ctx.excall_state.script_proc_pop_requested = true;
            self.ctx.request_proc_boundary(runtime::ProcKind::Script);
        }
        if self.cf_branch_trace_interesting_line() {
            self.sg_cf_branch_trace(
                self.stream.get_prg_cntr(),
                format!(
                    "kind=RETURN_RESTORED ret_form={} args={:?}",
                    saved.ret_form, args
                ),
            );
        }
        self.sg_omv_trace(format!(
            "scene_return_restored scene={:?} scene_no={:?} line={} pc=0x{:x} call_depth={} scene_stack={}",
            self.current_scene_name,
            self.current_scene_no,
            self.current_line_no,
            self.stream.get_prg_cntr(),
            self.call_stack.len(),
            self.scene_stack.len()
        ));
        Ok(true)
    }

    fn exec_call_stack_control(&mut self, op: i32, ret_form: i32, args: &[Value]) -> Result<bool> {
        use crate::runtime::forms::codes::{
            ELM_GLOBAL_DEL_CALL_STACK, ELM_GLOBAL_GET_CALL_STACK_CNT,
            ELM_GLOBAL_INIT_CALL_STACK, ELM_GLOBAL_SET_CALL_STACK_CNT,
        };
        match op {
            ELM_GLOBAL_GET_CALL_STACK_CNT => {
                if ret_form != self.cfg.fm_void {
                    self.push_int(self.call_stack_depth() as i32);
                }
            }
            ELM_GLOBAL_INIT_CALL_STACK => self.truncate_script_calls(1)?,
            ELM_GLOBAL_DEL_CALL_STACK | ELM_GLOBAL_SET_CALL_STACK_CNT => {
                if let Some(count) = args.first().and_then(Value::as_i64).filter(|&count| count > 0) {
                    let count = count as usize;
                    let target = if op == ELM_GLOBAL_DEL_CALL_STACK {
                        self.call_stack_depth().saturating_sub(count)
                    } else {
                        count
                    };
                    self.truncate_script_calls(target)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn exec_builtin_global_control(&mut self, form_id: i32, ret_form: i32) -> Result<bool> {
        match form_id {
            constants::elm_value::GLOBAL_SAVEPOINT => {
                // C++ `ELM_GLOBAL_SAVEPOINT` temporarily pushes 1 before
                // `tnm_set_save_point()` and then replaces it with return 0.
                // A later load resumes from the saved stream with that 1 still
                // on the int stack, allowing scripts to distinguish "loaded from
                // this SAVEPOINT" from normal forward execution.
                self.int_stack.push(1);
                self.build_local_save_snapshot();
                let _ = self.int_stack.pop();
                if ret_form != self.cfg.fm_void {
                    self.ctx.stack.push(Value::Int(0));
                }
                Ok(true)
            }
            constants::elm_value::GLOBAL_CLEAR_SAVEPOINT => {
                self.ctx.local_save_snapshot = None;
                Ok(true)
            }
            constants::elm_value::GLOBAL_CHECK_SAVEPOINT => {
                let has = self
                    .ctx
                    .local_save_snapshot
                    .as_ref()
                    .map(|s| !s.local_stream.is_empty())
                    .unwrap_or(false);
                self.ctx.stack.push(Value::Int(if has { 1 } else { 0 }));
                Ok(true)
            }
            constants::elm_value::GLOBAL_SELPOINT => {
                self.ctx.record_selection_save();
                Ok(true)
            }
            constants::elm_value::GLOBAL_CLEAR_SELPOINT => {
                self.ctx.clear_selection_saves();
                Ok(true)
            }
            constants::elm_value::GLOBAL_CHECK_SELPOINT => {
                self.ctx
                    .stack
                    .push(Value::Int(if self.has_sel_point() { 1 } else { 0 }));
                Ok(true)
            }
            constants::elm_value::GLOBAL_STACK_SELPOINT => {
                self.ctx.stack_selection_save();
                Ok(true)
            }
            constants::elm_value::GLOBAL_DROP_SELPOINT => {
                self.ctx.drop_selection_save();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn exec_builtin_scene_form(
        &mut self,
        elm: &[i32],
        form_id: i32,
        al_id: i32,
        ret_form: i32,
        args: &[Value],
    ) -> Result<bool> {
        const FORM_GLOBAL_JUMP: i32 = crate::runtime::forms::codes::elm_value::GLOBAL_JUMP;
        const FORM_GLOBAL_FARCALL: i32 = crate::runtime::forms::codes::elm_value::GLOBAL_FARCALL;
        const FORM_GLOBAL_SYSCOM: i32 = crate::runtime::forms::codes::FORM_GLOBAL_SYSCOM as i32;
        const FORM_SYSCOM: i32 = crate::runtime::forms::codes::FM_SYSCOM;
        const ELM_SYSCOM_CALL_EX: i32 = crate::runtime::forms::codes::elm_value::SYSCOM_CALL_EX;
        if matches!(form_id, FORM_GLOBAL_SYSCOM | FORM_SYSCOM)
            && elm.get(1).copied() == Some(constants::elm_value::SYSCOM_GET_TOTAL_PLAY_TIME)
            && args.len() == 5
        {
            let ms = self.ctx.globals.syscom.total_play_time;
            let parts = [
                ms / 86_400_000,
                ms / 3_600_000 % 24,
                ms / 60_000 % 60,
                ms / 1_000 % 60,
                ms % 1_000,
            ];
            for (target, value) in args.iter().zip(parts) {
                if let Value::Element(element) = target {
                    self.exec_assign(element.clone(), 1, Value::Int(i64::from(value as i32)))?;
                }
            }
            return Ok(true);
        }
        if (form_id == FORM_GLOBAL_SYSCOM || form_id == FORM_SYSCOM)
            && elm.get(1).copied() == Some(ELM_SYSCOM_CALL_EX)
        {
            self.sg_omv_trace_command(
                "builtin",
                elm,
                form_id,
                ELM_SYSCOM_CALL_EX,
                al_id,
                self.cfg.fm_void,
                args,
            );
            let scene_name = args.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let z_no = if al_id == 1 {
                args.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as i32
            } else {
                0
            };
            let scratch_args = if al_id == 1 && args.len() > 2 {
                &args[2..]
            } else {
                &[]
            };
            self.farcall_scene_name_ex(scene_name, z_no, self.cfg.fm_void, true, scratch_args)?;
            self.ctx.request_proc_boundary(runtime::ProcKind::Script);
            self.ctx.stack.clear();
            return Ok(true);
        }
        if form_id == FORM_GLOBAL_JUMP {
            self.sg_omv_trace_command("builtin", &[], form_id, form_id, al_id, ret_form, args);
            let scene_name = args.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let z_no = if al_id >= 1 {
                args.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as i32
            } else {
                0
            };
            if !scene_name.is_empty() {
                self.jump_to_scene_name(scene_name, z_no)?;
            }
            return Ok(true);
        }
        if form_id == FORM_GLOBAL_FARCALL {
            self.sg_omv_trace_command("builtin", &[], form_id, form_id, al_id, ret_form, args);
            let scene_name = args.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let z_no = if al_id >= 1 {
                args.get(1).and_then(|v| v.as_i64()).unwrap_or(0) as i32
            } else {
                0
            };
            if !scene_name.is_empty() {
                self.farcall_scene_name_ex(
                    scene_name,
                    z_no,
                    self.cfg.fm_int,
                    false,
                    if al_id >= 1 && args.len() > 2 {
                        &args[2..]
                    } else {
                        &[]
                    },
                )?;
            } else {
                self.push_default_for_ret(self.cfg.fm_int);
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn take_ctx_return(&mut self, ret_form: i32) -> Result<()> {
        if ret_form == self.cfg.fm_void {
            self.ctx.stack.clear();
            return Ok(());
        }

        let v = self.ctx.pop();
        match ret_form {
            f if f == self.cfg.fm_int || f == self.cfg.fm_label => match v {
                Some(Value::Int(n)) => self.push_int(n as i32),
                Some(Value::NamedArg { value, .. }) => match *value {
                    Value::Int(n) => self.push_int(n as i32),
                    _ => bail!("non-int ctx return for form {}", ret_form),
                },
                Some(_) => bail!("non-int ctx return for form {}", ret_form),
                None => bail!(
                    "missing ctx return int for form {}: scene={} scene_no={} line={} pc=0x{:x} vm_call={:?}",
                    ret_form,
                    self.current_scene_name.as_deref().unwrap_or("<none>"),
                    self.current_scene_no
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    self.current_line_no,
                    self.stream.get_prg_cntr(),
                    self.ctx.vm_call
                ),
            },
            f if f == self.cfg.fm_str => match v {
                Some(Value::Str(s)) => self.push_str(s),
                Some(Value::NamedArg { value, .. }) => match *value {
                    Value::Str(s) => self.push_str(s),
                    _ => bail!("non-str ctx return for form {}", ret_form),
                },
                Some(_) => bail!("non-str ctx return for form {}", ret_form),
                None => bail!("missing ctx return str for form {}", ret_form),
            },
            f if f == self.cfg.fm_list => match v {
                Some(Value::Element(elm)) => self.push_element(elm),
                Some(Value::NamedArg { value, .. }) => match *value {
                    Value::Element(elm) => self.push_element(elm),
                    _ => bail!("non-element ctx return for FM_LIST"),
                },
                Some(Value::List(_)) => {
                    bail!("FM_LIST ctx return used raw Value::List; expected element reference")
                }
                Some(_) => bail!("non-element ctx return for FM_LIST"),
                None => bail!("missing ctx return element for FM_LIST"),
            },
            _ => match v {
                Some(Value::Element(elm)) => self.push_element(elm),
                Some(Value::NamedArg { value, .. }) => match *value {
                    Value::Element(elm) => self.push_element(elm),
                    _ => bail!("non-element ctx return for form {}", ret_form),
                },
                Some(_) => bail!("non-element ctx return for form {}", ret_form),
                None => bail!("missing ctx return element for form {}", ret_form),
            },
        }
        Ok(())
    }

    fn push_default_for_ret(&mut self, ret_form: i32) {
        if ret_form == self.cfg.fm_int || ret_form == self.cfg.fm_label {
            self.push_int(0);
        } else if ret_form == self.cfg.fm_str {
            self.push_str(String::new());
        }
    }

    fn update_compact_context_from_element(&mut self, elm: &[i32]) {
        let Some(raw_stage_form) = elm.first().copied() else {
            return;
        };
        if !crate::runtime::forms::stage::is_stage_form_id(&self.ctx, raw_stage_form) {
            return;
        }
        let stage_form =
            crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, raw_stage_form) as i32;
        let elm_array = if self.ctx.ids.elm_array != 0 {
            self.ctx.ids.elm_array
        } else {
            crate::runtime::forms::codes::ELM_ARRAY
        };
        let stage_object = if self.ctx.ids.stage_elm_object != 0 {
            self.ctx.ids.stage_elm_object
        } else {
            crate::runtime::forms::codes::STAGE_ELM_OBJECT
        };
        let stage_mwnd = crate::runtime::forms::codes::STAGE_ELM_MWND;
        let stage_btnselitem = crate::runtime::forms::codes::STAGE_ELM_BTNSELITEM;

        fn is_array_token(token: i32, elm_array: i32) -> bool {
            token == elm_array || token == crate::runtime::forms::codes::ELM_ARRAY
        }

        fn object_chain_tail_is_plain_object_ref(
            elm: &[i32],
            mut pos: usize,
            elm_array: i32,
        ) -> bool {
            let object_child = crate::runtime::forms::codes::elm_value::OBJECT_CHILD;
            while pos + 2 < elm.len()
                && elm[pos] == object_child
                && is_array_token(elm[pos + 1], elm_array)
            {
                if elm[pos + 2] < 0 {
                    return false;
                }
                pos += 3;
            }
            pos == elm.len()
        }

        let resolved = if elm.len() >= 6
            && crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, elm[0]) as i32
                == stage_form
            && is_array_token(elm[1], elm_array)
            && elm[2] >= 0
            && elm[3] == stage_object
            && is_array_token(elm[4], elm_array)
            && elm[5] >= 0
            && object_chain_tail_is_plain_object_ref(elm, 6, elm_array)
        {
            Some((elm[2] as i64, elm[5] as usize))
        } else if elm.len() >= 9
            && crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, elm[0]) as i32
                == stage_form
            && is_array_token(elm[1], elm_array)
            && elm[2] >= 0
            && elm[3] == stage_mwnd
            && is_array_token(elm[4], elm_array)
            && elm[5] >= 0
            && matches!(
                elm[6],
                crate::runtime::forms::codes::elm_value::MWND_OBJECT
                    | crate::runtime::forms::codes::elm_value::MWND_BUTTON
                    | crate::runtime::forms::codes::elm_value::MWND_FACE
            )
            && is_array_token(elm[7], elm_array)
            && elm[8] >= 0
            && object_chain_tail_is_plain_object_ref(elm, 9, elm_array)
        {
            Some((elm[2] as i64, elm[8] as usize))
        } else if elm.len() >= 9
            && crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, elm[0]) as i32
                == stage_form
            && is_array_token(elm[1], elm_array)
            && elm[2] >= 0
            && elm[3] == stage_btnselitem
            && is_array_token(elm[4], elm_array)
            && elm[5] >= 0
            && elm[6] == crate::runtime::forms::codes::ELM_BTNSELITEM_OBJECT
            && is_array_token(elm[7], elm_array)
            && elm[8] >= 0
            && object_chain_tail_is_plain_object_ref(elm, 9, elm_array)
        {
            Some((elm[2] as i64, elm[8] as usize))
        } else {
            None
        };

        let Some((stage_idx, fallback_obj_idx)) = resolved else {
            return;
        };
        let runtime_slot = self.runtime_slot_from_object_chain(stage_idx, fallback_obj_idx, elm);
        let prev_chain = self.ctx.globals.current_object_chain.clone();
        let prev_stage_object = self.ctx.globals.current_stage_object;
        self.ctx.globals.current_object_chain = Some(elm.to_vec());
        self.ctx.globals.current_stage_object = Some((stage_idx, runtime_slot));
        if Self::sg_mwnd_object_trace_enabled() && Self::sg_mwnd_chain_interesting(elm) {
            self.sg_mwnd_object_trace(format!(
                "update_compact_context elm={:?} resolved_stage={} fallback_idx={} runtime_slot={} prev_chain={:?} prev_stage_object={:?}",
                elm,
                stage_idx,
                fallback_obj_idx,
                runtime_slot,
                prev_chain,
                prev_stage_object
            ));
        }
    }

    fn update_compact_context_from_object_dispatch_chain(&mut self, elm: &[i32]) {
        let Some(raw_stage_form) = elm.first().copied() else {
            return;
        };
        if !crate::runtime::forms::stage::is_stage_form_id(&self.ctx, raw_stage_form) {
            return;
        }
        let stage_form =
            crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, raw_stage_form) as i32;
        let elm_array = if self.ctx.ids.elm_array != 0 {
            self.ctx.ids.elm_array
        } else {
            crate::runtime::forms::codes::ELM_ARRAY
        };
        let stage_object = if self.ctx.ids.stage_elm_object != 0 {
            self.ctx.ids.stage_elm_object
        } else {
            crate::runtime::forms::codes::STAGE_ELM_OBJECT
        };
        let stage_mwnd = crate::runtime::forms::codes::STAGE_ELM_MWND;
        let stage_btnselitem = crate::runtime::forms::codes::STAGE_ELM_BTNSELITEM;
        let object_child = crate::runtime::forms::codes::elm_value::OBJECT_CHILD;

        fn is_array_token(token: i32, elm_array: i32) -> bool {
            token == elm_array || token == crate::runtime::forms::codes::ELM_ARRAY
        }

        let mut pos = if elm.len() >= 6
            && crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, elm[0]) as i32
                == stage_form
            && is_array_token(elm[1], elm_array)
            && elm[2] >= 0
            && elm[3] == stage_object
            && is_array_token(elm[4], elm_array)
            && elm[5] >= 0
        {
            6usize
        } else if elm.len() >= 9
            && crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, elm[0]) as i32
                == stage_form
            && is_array_token(elm[1], elm_array)
            && elm[2] >= 0
            && elm[3] == stage_mwnd
            && is_array_token(elm[4], elm_array)
            && elm[5] >= 0
            && matches!(
                elm[6],
                crate::runtime::forms::codes::elm_value::MWND_OBJECT
                    | crate::runtime::forms::codes::elm_value::MWND_BUTTON
                    | crate::runtime::forms::codes::elm_value::MWND_FACE
            )
            && is_array_token(elm[7], elm_array)
            && elm[8] >= 0
        {
            9usize
        } else if elm.len() >= 9
            && crate::runtime::forms::stage::stage_storage_form_id(&self.ctx, elm[0]) as i32
                == stage_form
            && is_array_token(elm[1], elm_array)
            && elm[2] >= 0
            && elm[3] == stage_btnselitem
            && is_array_token(elm[4], elm_array)
            && elm[5] >= 0
            && elm[6] == crate::runtime::forms::codes::ELM_BTNSELITEM_OBJECT
            && is_array_token(elm[7], elm_array)
            && elm[8] >= 0
        {
            9usize
        } else {
            return;
        };

        while pos + 2 < elm.len()
            && elm[pos] == object_child
            && is_array_token(elm[pos + 1], elm_array)
            && elm[pos + 2] >= 0
        {
            pos += 3;
        }

        let object_ref = elm[..pos].to_vec();
        if Self::sg_mwnd_object_trace_enabled() && Self::sg_mwnd_chain_interesting(elm) {
            self.sg_mwnd_object_trace(format!(
                "update_context_from_dispatch elm={:?} object_ref={:?} pos={}",
                elm, object_ref, pos
            ));
        }
        self.update_compact_context_from_element(&object_ref);
    }

    fn push_return_value_raw(&mut self, v: Value) {
        match v {
            Value::NamedArg { value, .. } => self.push_return_value_raw(*value),
            Value::Int(n) => self.push_int(n as i32),
            Value::Str(s) => self.push_str(s),
            Value::Element(elm) => {
                self.update_compact_context_from_element(&elm);
                self.push_element(elm);
            }
            Value::List(_) => {
                panic!("raw Value::List reached push_return_value_raw; expected runtime ref");
            }
        }
    }

    // ---------------------------------------------------------------------
    // Arithmetic / comparisons
    // ---------------------------------------------------------------------

    fn exec_operate_1(&mut self, form_code: i32, opr: u8) -> Result<()> {
        if form_code != self.cfg.fm_int {
            self.trace_unknown_form(form_code, "exec_operate_1");
            self.push_int(0);
            return Ok(());
        }

        let v = self.pop_int()?;
        let out = match opr {
            OP_PLUS => v,
            OP_MINUS => v.wrapping_neg(),
            OP_TILDE => !v,
            _ => v,
        };
        if self.cf_condition_trace_interesting_line() {
            self.sg_cf_condition_trace(
                self.stream.get_prg_cntr(),
                format!(
                    "kind=OPERATE_1 op={} in={} out={}",
                    Self::cf_condition_op_name(opr),
                    v,
                    out
                ),
            );
        }
        self.push_int(out);
        Ok(())
    }

    fn exec_operate_2(&mut self, form_l: i32, form_r: i32, opr: u8) -> Result<()> {
        // int/int
        if form_l == self.cfg.fm_int && form_r == self.cfg.fm_int {
            let r = self.pop_int()?;
            let l = self.pop_int()?;
            let out = self.calc_int_int(l, r, opr);
            if self.cf_condition_trace_interesting_line() {
                self.sg_cf_condition_trace(
                    self.stream.get_prg_cntr(),
                    format!(
                        "kind=OPERATE_2 op={} left={} right={} out={}",
                        Self::cf_condition_op_name(opr),
                        l,
                        r,
                        out
                    ),
                );
            }
            self.push_int(out);
            return Ok(());
        }

        // str/int
        if form_l == self.cfg.fm_str && form_r == self.cfg.fm_int {
            let r = self.pop_int()?;
            let l = self.pop_str()?;
            let out = self.calc_str_int(l, r, opr);
            self.push_str(out);
            return Ok(());
        }

        // str/str
        if form_l == self.cfg.fm_str && form_r == self.cfg.fm_str {
            let r = self.pop_str()?;
            let l = self.pop_str()?;
            let out = self.calc_str_str(l, r, opr);
            match out {
                Value::Int(n) => self.push_int(n as i32),
                Value::Str(s) => self.push_str(s),
                _ => {
                    self.push_int(0);
                }
            }
            return Ok(());
        }

        // Unknown combo.
        self.trace_unknown_form(form_l, "exec_operate_2.left");
        self.trace_unknown_form(form_r, "exec_operate_2.right");
        self.push_int(0);
        Ok(())
    }

    fn calc_int_int(&mut self, l: i32, r: i32, opr: u8) -> i32 {
        match opr {
            OP_PLUS => l.wrapping_add(r),
            OP_MINUS => l.wrapping_sub(r),
            OP_MULTIPLE => l.wrapping_mul(r),
            OP_DIVIDE => {
                if r == 0 {
                    0
                } else {
                    l.wrapping_div(r)
                }
            }
            OP_AMARI => {
                if r == 0 {
                    0
                } else {
                    l.wrapping_rem(r)
                }
            }

            OP_EQUAL => (l == r) as i32,
            OP_NOT_EQUAL => (l != r) as i32,
            OP_GREATER => (l > r) as i32,
            OP_GREATER_EQUAL => (l >= r) as i32,
            OP_LESS => (l < r) as i32,
            OP_LESS_EQUAL => (l <= r) as i32,

            OP_LOGICAL_OR => ((l != 0) || (r != 0)) as i32,
            OP_LOGICAL_AND => ((l != 0) && (r != 0)) as i32,

            OP_OR => l | r,
            OP_AND => l & r,
            OP_HAT => l ^ r,
            OP_SL => l.wrapping_shl((r as u32) & 31),
            OP_SR => l.wrapping_shr((r as u32) & 31),
            OP_SR3 => ((l as u32).wrapping_shr((r as u32) & 31)) as i32,

            _ => 0,
        }
    }

    fn calc_str_int(&mut self, s: String, n: i32, opr: u8) -> String {
        match opr {
            OP_MULTIPLE => {
                if n <= 0 {
                    return String::new();
                }
                let mut out = String::new();
                for _ in 0..(n as usize) {
                    out.push_str(&s);
                }
                out
            }
            _ => s,
        }
    }

    fn calc_str_str(&mut self, l: String, r: String, opr: u8) -> Value {
        match opr {
            OP_PLUS => Value::Str(format!("{l}{r}")),
            OP_EQUAL | OP_NOT_EQUAL | OP_GREATER | OP_GREATER_EQUAL | OP_LESS | OP_LESS_EQUAL => {
                // Tona3 folds only ASCII capitals, then compares Windows UTF-16 code units.
                let (mut l, mut r) = (l, r);
                l.make_ascii_lowercase();
                r.make_ascii_lowercase();
                let cmp = l.encode_utf16().cmp(r.encode_utf16());
                let b = match opr {
                    OP_EQUAL => cmp == std::cmp::Ordering::Equal,
                    OP_NOT_EQUAL => cmp != std::cmp::Ordering::Equal,
                    OP_GREATER => cmp == std::cmp::Ordering::Greater,
                    OP_GREATER_EQUAL => cmp != std::cmp::Ordering::Less,
                    OP_LESS => cmp == std::cmp::Ordering::Less,
                    OP_LESS_EQUAL => cmp != std::cmp::Ordering::Greater,
                    _ => false,
                };
                Value::Int(b as i64)
            }
            _ => Value::Int(0),
        }
    }
}

#[cfg(test)]
mod user_command_resolution_tests {
    use super::resolve_named_user_command_number;
    use std::collections::HashMap;

    #[test]
    fn include_command_shadows_same_named_scene_command() {
        let include_names = HashMap::from([(2, "Bg_Change".to_string())]);
        let local_names = HashMap::from([(7, "bg_change".to_string())]);
        assert_eq!(
            resolve_named_user_command_number(&include_names, &local_names, 5, "BG_CHANGE"),
            Some((2, true))
        );
    }

    #[test]
    fn scene_command_number_is_offset_by_include_count() {
        let include_names = HashMap::new();
        let local_names = HashMap::from([(7, "local_proc".to_string())]);
        assert_eq!(
            resolve_named_user_command_number(&include_names, &local_names, 5, "LOCAL_PROC"),
            Some((12, false))
        );
    }
}

#[cfg(test)]
mod call_property_reference_tests {
    use super::*;
    use crate::runtime::forms::codes::FM_INTREF;
    use crate::scene_stream::SceneStream;
    use std::path::PathBuf;

    fn empty_scene_chunk() -> Vec<u8> {
        const HEADER_WORDS: usize = 33;
        const HEADER_SIZE: i32 = (HEADER_WORDS * 4) as i32;
        let mut words = [0i32; HEADER_WORDS];
        for idx in [
            0usize, 1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 27, 29, 31,
        ] {
            words[idx] = HEADER_SIZE;
        }
        let mut out = Vec::with_capacity(HEADER_SIZE as usize);
        for word in words {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }

    #[test]
    fn scalar_call_reference_is_resolved_in_two_property_steps() {
        let chunk = empty_scene_chunk();
        let stream = SceneStream::new(&chunk).expect("empty scene stream");
        let ctx = CommandContext::new(PathBuf::from("."));
        let mut vm = SceneVm::new(stream, ctx);

        let user_prop_id = 7u16;
        let target = vec![constants::elm::create(
            constants::elm::OWNER_USER_PROP,
            0,
            user_prop_id as i32,
        )];
        let mut target_cell = UserPropCell::new(vm.cfg.fm_int, target.clone());
        target_cell.int_value = 42;
        vm.user_props.insert(user_prop_id, target_cell);

        let call_prop_id = 0;
        let call_prop_element = vec![constants::elm::create(
            constants::elm::OWNER_CALL_PROP,
            0,
            call_prop_id,
        )];
        vm.call_stack
            .last_mut()
            .expect("base call frame")
            .user_props
            .push(CallProp {
                prop_id: call_prop_id,
                form: FM_INTREF,
                decl_size: 0,
                element: target.clone(),
                value: CallPropValue::Element(target.clone()),
            });

        // The compiler emits CD_PROPERTY once inside bs_elm_list() to replace
        // CALL_PROP with its referenced element, then emits another CD_PROPERTY
        // when the expression needs the scalar value.
        vm.exec_property(call_prop_element)
            .expect("first reference property step");
        let resolved_target = vm.pop_element().expect("referenced element");
        assert_eq!(resolved_target, target);

        vm.exec_property(resolved_target)
            .expect("second scalar property step");
        assert_eq!(vm.pop_int().expect("referenced int value"), 42);
    }
}

#[cfg(test)]
mod user_prop_command_tests {
    use super::*;
    use crate::runtime::forms::codes::{
        ELM_ARRAY, ELM_INTLIST_GET_SIZE, ELM_INTLIST_RESIZE, ELM_STRLIST_GET_SIZE,
        ELM_STRLIST_RESIZE,
    };
    use crate::scene_stream::SceneStream;
    use std::path::PathBuf;

    fn empty_scene_chunk() -> Vec<u8> {
        const HEADER_WORDS: usize = 33;
        const HEADER_SIZE: i32 = (HEADER_WORDS * 4) as i32;
        let mut words = [0i32; HEADER_WORDS];
        for idx in [
            0usize, 1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 27, 29, 31,
        ] {
            words[idx] = HEADER_SIZE;
        }
        let mut out = Vec::with_capacity(HEADER_SIZE as usize);
        for word in words {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }

    pub(super) fn test_vm() -> SceneVm<'static> {
        let chunk = Box::leak(empty_scene_chunk().into_boxed_slice());
        let stream = SceneStream::new(chunk).expect("empty scene stream");
        SceneVm::new(stream, CommandContext::new(PathBuf::from(".")))
    }

    #[test]
    fn object_argument_pops_only_the_source_element() {
        use codes::elm_value::{GLOBAL_BACK, GLOBAL_FRONT, OBJECT_CREATE_COPY_FROM, STAGE_OBJECT};
        let mut vm = test_vm();
        let command = vec![GLOBAL_BACK, STAGE_OBJECT, ELM_ARRAY, 1, OBJECT_CREATE_COPY_FROM];
        let source = vec![GLOBAL_FRONT, STAGE_OBJECT, ELM_ARRAY, 1];
        vm.push_element(command.clone());
        vm.push_element(source.clone());
        let arg = vm.pop_value_for_form(codes::FM_OBJECT).unwrap();
        assert!(matches!(arg, Value::Element(element) if element == source));
        assert_eq!(vm.pop_element().unwrap(), command);
        assert!(vm.unknown_forms.is_empty());
    }

    #[test]
    fn syscom_get_total_play_time_writes_all_five_references() {
        let mut vm = test_vm();
        vm.ctx.globals.syscom.total_play_time = 93_784_005;
        let mut references = (0..5)
            .map(|index| Value::Element(vec![codes::ELM_GLOBAL_G, ELM_ARRAY, index]))
            .collect();
        vm.exec_command(
            vec![codes::ELM_GLOBAL_SYSCOM, codes::ELM_SYSCOM_GET_TOTAL_PLAY_TIME],
            0,
            vm.cfg.fm_void,
            &mut references,
        ).unwrap();
        assert_eq!(&vm.ctx.globals.int_lists[&(codes::ELM_GLOBAL_G as u32)][..5], &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn cg_unlock_property_is_not_rewritten_as_a_compact_object() {
        let mut vm = test_vm();
        vm.ctx.tables.cg_flags = vec![0, 1, 0];
        vm.ctx.globals.current_stage_object = Some((0, 0));
        vm.ctx.globals.current_object_chain = Some(vec![49, ELM_ARRAY, 0, 2, ELM_ARRAY, 0]);
        vm.push_int(1234); // The caller's unfinished expression must survive.
        vm.exec_property(vec![codes::FORM_GLOBAL_CGTABLE as i32, 0, ELM_ARRAY, 1])
            .unwrap();
        assert_eq!(vm.pop_int().unwrap(), 1);
        assert_eq!(vm.pop_int().unwrap(), 1234);
        assert!(vm.int_stack.is_empty());
        assert!(vm.element_points.is_empty());
    }

    #[test]
    fn global_completion_flags_do_not_alias_parent_slots_or_object_children() {
        for object_context in [false, true] {
            let mut vm = test_vm();
            let g = codes::ELM_GLOBAL_G as u32;
            vm.ctx.globals.int_lists.get_mut(&g).unwrap()[1] = 7;
            vm.ctx
                .globals
                .int_props
                .entry(1)
                .or_default()
                .insert(g as i32, 99);
            if object_context {
                vm.ctx.globals.current_stage_object = Some((1, 0));
                vm.ctx.globals.current_object_chain = Some(vec![49, ELM_ARRAY, 1, 2, ELM_ARRAY, 0]);
            }
            vm.exec_property(vec![g as i32, ELM_ARRAY, 1]).unwrap();
            assert_eq!(vm.pop_int().unwrap(), 7);
            vm.exec_assign(vec![g as i32, ELM_ARRAY, 1], 1, Value::Int(42))
                .unwrap();
            assert_eq!(vm.ctx.globals.int_lists[&g][1], 42);
            assert_eq!(vm.ctx.globals.int_props[&1][&(g as i32)], 99);
            vm.ctx
                .globals
                .str_lists
                .get_mut(&(codes::ELM_GLOBAL_M as u32))
                .unwrap()[1] = "saved name".into();
            vm.exec_property(vec![codes::ELM_GLOBAL_M, ELM_ARRAY, 1])
                .unwrap();
            assert_eq!(vm.pop_str().unwrap(), "saved name");
        }
    }

    #[test]
    fn extra_buttons_use_the_current_slot_and_wrap_at_its_item_count() {
        let mut vm = test_vm();
        vm.ctx.tables.gameexe = Some(siglus_assets::gameexe::GameexeConfig::from_text(
            "#SYSCOMMENU.LOCAL_EXTRA_MODE.001.ITEM_CNT=2\n#CONFIG.GLOBAL_EXTRA_MODE.002.ITEM_CNT=4\n",
        ));
        vm.ctx.globals.syscom.local_extra_modes[1].value = 1;
        vm.ctx.globals.syscom.original_config.global_extra_mode_flag[2] = 2;
        vm.run_pending_button_syscom_action(13, 1, 1).unwrap();
        vm.run_pending_button_syscom_action(15, 2, 2).unwrap();
        assert_eq!(vm.ctx.globals.syscom.local_extra_modes[1].value, 0);
        assert_eq!(
            vm.ctx.globals.syscom.original_config.global_extra_mode_flag[2],
            3
        );
        vm.run_pending_button_syscom_action(15, 2, 3).unwrap();
        assert_eq!(
            vm.ctx.globals.syscom.original_config.global_extra_mode_flag[2],
            0
        );
        for index in [-1, 4] {
            vm.dispatch_syscom_button_op(
                crate::runtime::forms::codes::syscom_op::SET_LOCAL_EXTRA_MODE_VALUE,
                &[Value::Int(index), Value::Int(7)],
            )
            .unwrap();
        }
        assert_eq!(vm.ctx.globals.syscom.local_extra_modes[0].value, 0);
        assert_eq!(vm.ctx.globals.syscom.local_extra_modes[3].value, 0);
    }

    #[test]
    fn script_comparison_uses_ascii_folding_and_utf16_order() {
        let mut vm = test_vm();
        for (left, right, op, result) in [
            ("AbC", "aBc", OP_EQUAL, 1),
            ("\u{ff21}", "\u{ff41}", OP_EQUAL, 0),
            ("\u{c9}", "\u{e9}", OP_NOT_EQUAL, 1),
            ("\u{1f600}", "\u{e000}", OP_LESS, 1),
            ("\u{e000}", "\u{1f600}", OP_GREATER, 1),
        ] {
            let value = vm.calc_str_str(left.into(), right.into(), op);
            assert_eq!(value.as_i64(), Some(result));
        }
        let joined = vm.calc_str_str("A".into(), "B".into(), OP_PLUS);
        assert_eq!(joined.as_str(), Some("AB"));
    }

    #[test]
    fn extended_settings_skip_the_word_before_savepoint_flags() {
        let mut vm = test_vm();
        for disabled in [false, true] {
            let mut bytes = vm.build_cpp_local_data_pod();
            bytes.splice(344..344, [0xff; 4]);
            bytes[350] = u8::from(disabled);
            // Three empty stacks, timers, menu toggles, extra slots and empty fog.
            bytes.extend([0; 24]);
            bytes.extend([1; 30]);
            bytes.extend([0; 46]);
            bytes.extend([0; 4 + 52]);
            for _ in 0..7 {
                bytes.extend_from_slice(&((bytes.len() + 8) as i32).to_le_bytes());
                bytes.extend_from_slice(&0i32.to_le_bytes());
            }
            let mut rd = crate::original_save::OriginalStreamReader::new(&bytes);
            vm.read_cpp_local_data_pod(&mut rd).unwrap();
            assert_eq!(rd.position(), 360);
            assert_eq!(vm.ctx.globals.script.dont_set_save_point, disabled);
            assert!(!vm.ctx.globals.cg_table_off);
        }
    }

    #[test]
    fn native_rect_object_save_round_trip_preserves_high_alpha_argb() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let vm = test_vm();
        for color_argb in [
            0xFF00_0000_u32,
            0xFFFF_FFFF_u32,
            0xCC12_3456_u32,
            0x0011_2233_u32,
        ] {
            let mut obj = runtime::globals::ObjectState::default();
            obj.init_param_like();
            obj.used = true;
            obj.object_type = 1;
            obj.rect_param.left = 0;
            obj.rect_param.top = 0;
            obj.rect_param.right = 1920;
            obj.rect_param.bottom = 190;
            obj.rect_param.color_argb = color_argb;

            let mut w = OriginalStreamWriter::new();
            vm.write_cpp_object(&mut w, &obj);
            let bytes = w.into_inner();
            let mut rd = OriginalStreamReader::new(&bytes);
            let restored = SceneVm::read_cpp_object(&mut rd).unwrap();
            assert_eq!(restored.object_type, 1);
            assert_eq!(restored.rect_param.color_argb, color_argb);
            assert!(rd.remaining().is_empty());
        }
    }

    #[test]
    fn complete_local_stream_preserves_wait_and_host_flow_at_savepoint() {
        use runtime::flow::{HostFlowSnapshot, ProcType};
        let mut vm = test_vm();
        vm.ctx.wait.wait_object_emote(123, 1, 3, true, true);
        vm.ctx.wait.pending_value = Some(Value::Int(17));
        let mut flow = HostFlowSnapshot::default();
        flow.flow.push(ProcType::Script, 8);
        vm.ctx.host_flow_snapshot = Some(flow);
        let stream = vm.build_original_local_stream();
        vm.ctx.wait.clear();
        vm.ctx.host_flow_snapshot = None;
        vm.parse_original_local_stream(&stream).unwrap();
        assert!(vm.ctx.wait.needs_runtime_poll());
        assert!(vm.ctx.wait.waiting_for_key);
        assert_eq!(
            vm.ctx.wait.pending_value.as_ref().unwrap().as_i64(),
            Some(17)
        );
        assert_eq!(
            vm.ctx
                .host_flow_snapshot
                .as_ref()
                .unwrap()
                .flow
                .top()
                .unwrap()
                .option,
            8
        );
    }

    #[test]
    fn native_message_history_preserves_full_save_ids_without_inventing_slots() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let mut vm = test_vm();
        let ids = [
            [2026, 9, 8, 23, 15, 42, 999],
            [u16::MAX, 0, 1, 2, 3, 4, u16::MAX],
        ];
        let mut history = runtime::globals::MsgBackState::default();
        for (index, id) in ids.iter().enumerate() {
            history.add_msg("中文 / 日本語", "debug", 3, 20 + index as i64);
            history.history[history.history_insert_pos].save_id = *id;
            history.history[history.history_insert_pos].save_id_check_flag = index == 0;
            history.next();
        }
        vm.ctx.globals.msgbk_forms.insert(123, history);
        let mut writer = OriginalStreamWriter::new();
        vm.write_cpp_msg_back(&mut writer);
        let bytes = writer.into_inner();
        let mut reader = OriginalStreamReader::new(&bytes);
        let loaded = SceneVm::read_cpp_msg_back(&mut reader).unwrap();
        assert!(reader.remaining().is_empty());
        assert_eq!(loaded.history_cnt, 2);
        for (index, id) in ids.iter().enumerate() {
            assert_eq!(loaded.history[index].save_id, *id);
            assert_eq!(loaded.history[index].msg_str, "中文 / 日本語");
            assert_eq!(loaded.history[index].save_id_check_flag, index == 0);
        }
        vm.ctx.globals.msgbk_forms.insert(123, loaded);
        let mut writer = OriginalStreamWriter::new();
        vm.write_cpp_msg_back(&mut writer);
        assert_eq!(writer.into_inner(), bytes);
    }

    fn native_record(
        vm: &SceneVm<'_>,
        kind: i32,
        element: &[i32],
        args: &[UserPropCell],
        key: bool,
        skip_disabled: bool,
        returns: bool,
        option: i32,
    ) -> Vec<u8> {
        let mut w = crate::original_save::OriginalStreamWriter::new();
        w.push_i32(kind);
        w.push_element(element);
        w.push_i32(7);
        w.push_extend_items(args, |w, cell| vm.write_cpp_prop(w, 13, cell));
        w.push_bool(key);
        w.push_bool(skip_disabled);
        w.push_bool(returns);
        w.push_i32(option);
        w.into_inner()
    }

    #[test]
    #[ignore = "manual unoptimized Debug serialization benchmark; no game files or UI"]
    fn profile_sparse_stage_savepoint() {
        let mut vm = test_vm();
        let form = if vm.ctx.ids.form_global_stage != 0 {
            vm.ctx.ids.form_global_stage
        } else {
            codes::FORM_GLOBAL_STAGE
        };
        let stage = vm.ctx.globals.stage_forms.entry(form).or_default();
        for index in [0, 1] {
            stage.ensure_object_list(index, 512);
        }
        let first = vm.build_original_local_stream();
        let start = std::time::Instant::now();
        for _ in 0..50 {
            std::hint::black_box(vm.build_original_local_stream());
        }
        eprintln!(
            "sparse_save: 1024 objects, {} bytes, 50 snapshots {:.3} ms",
            first.len(),
            start.elapsed().as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn packed_native_event_writes_match_scalar_little_endian_bytes() {
        use crate::original_save::OriginalStreamWriter;
        for value in [i32::MIN, -1, 0, 1, i32::MAX] {
            for loop_type in [-1, 0, 1, 2] {
                let event = runtime::int_event::IntEvent {
                    def_value: value,
                    value,
                    cur_time: 17,
                    end_time: 1000,
                    delay_time: 3,
                    start_value: -200,
                    cur_value: 777,
                    end_value: 200,
                    loop_type,
                    speed_type: 4,
                    real_flag: 1,
                };
                let raw: Vec<u8> = [value, value, 17, 1000, 3, -200, 777, 200, loop_type, 4, 1]
                    .into_iter()
                    .flat_map(i32::to_le_bytes)
                    .collect();
                let mut writer = OriginalStreamWriter::new();
                writer.push_bool(true); // Deliberately unaligned destination.
                SceneVm::write_cpp_int_event_raw(&mut writer, &event);
                assert_eq!(&writer.into_inner()[1..], raw);
                let mut compact = loop_type.to_le_bytes().to_vec();
                if loop_type == -1 {
                    compact.extend_from_slice(&value.to_le_bytes());
                } else {
                    compact.extend_from_slice(&raw);
                }
                let mut writer = OriginalStreamWriter::new();
                SceneVm::write_cpp_save_event(&mut writer, &event);
                assert_eq!(writer.into_inner(), compact);
            }
        }
    }

    #[test]
    fn batched_native_event_groups_match_scalar_for_idle_and_active_properties() {
        use crate::original_save::OriginalStreamWriter;
        for active_mask in 0u16..=255 {
            let events: [_; 8] = std::array::from_fn(|index| runtime::int_event::IntEvent {
                def_value: -100 + index as i32,
                value: i32::MIN + index as i32,
                cur_time: 17,
                end_time: 1000,
                delay_time: 3,
                start_value: -200,
                cur_value: 777,
                end_value: 200,
                loop_type: if active_mask & (1 << index) == 0 {
                    -1
                } else {
                    index as i32 % 3
                },
                speed_type: 4,
                real_flag: 1,
            });
            let mut expected = OriginalStreamWriter::new();
            expected.push_bool(true);
            for event in &events {
                SceneVm::write_cpp_save_event(&mut expected, event);
            }
            let mut actual = OriginalStreamWriter::new();
            actual.push_bool(true); // The native stream need not be aligned.
            SceneVm::write_cpp_save_events::<8>(
                &mut actual,
                std::array::from_fn(|index| &events[index]),
            );
            assert_eq!(
                actual.into_inner(),
                expected.into_inner(),
                "mask {active_mask}"
            );
        }
        let mut empty = OriginalStreamWriter::new();
        SceneVm::write_cpp_save_events(&mut empty, []);
        assert!(empty.into_inner().is_empty());
    }

    #[test]
    fn native_stack_without_rust_extensions_preserves_order_typed_args_and_resumes() {
        use runtime::flow::ProcType;
        let mut vm = test_vm();
        vm.ctx.globals.local_game_time = 100;
        let mut text = UserPropCell::new(vm.cfg.fm_str, vec![]);
        text.str_value = "日本語 / 中文".into();
        let records = vec![
            native_record(&vm, 1, &[], &[], false, false, false, 8),
            native_record(
                &vm,
                18,
                &[codes::ELM_GLOBAL_PRINT],
                &[text],
                false,
                false,
                false,
                9,
            ),
            native_record(&vm, 20, &[], &[], true, true, false, 200),
        ];
        vm.ctx.host_flow_snapshot = SceneVm::native_proc_flow(records.clone()).unwrap();
        let mut stream = vm.build_original_local_stream();
        let extension = stream.windows(4).rposition(|w| w == b"SGWL").unwrap();
        stream.truncate(extension);
        vm.ctx.host_flow_snapshot = None;
        vm.parse_original_local_stream(&stream).unwrap();
        let flow = &vm.ctx.host_flow_snapshot.as_ref().unwrap().flow;
        assert_eq!(flow.stack.len(), 3);
        assert_eq!(flow.stack[0].ty, ProcType::Script);
        for (frame, raw) in flow.stack.iter().zip(&records) {
            assert_eq!(&frame.native_record, raw);
        }
        let mut w = crate::original_save::OriginalStreamWriter::new();
        vm.write_cpp_runtime_proc_stack(&mut w);
        let bytes = w.into_inner();
        let mut rd = crate::original_save::OriginalStreamReader::new(&bytes);
        assert_eq!(vm.read_cpp_proc_record(&mut rd).unwrap(), records[2]);
        assert_eq!(rd.i32().unwrap(), 2);
        assert_eq!(vm.read_cpp_proc_record(&mut rd).unwrap(), records[0]);
        assert_eq!(vm.read_cpp_proc_record(&mut rd).unwrap(), records[1]);
        assert!(!vm.poll_native_proc(&records[2], false).unwrap());
        vm.ctx.globals.local_game_time = 200;
        assert!(vm.poll_native_proc(&records[2], true).unwrap());
        assert_eq!(vm.pop_int().unwrap(), 0);
    }

    #[test]
    fn indexed_local_groups_and_objects_keep_record_boundaries() {
        let mut bytes = vec![0; 152 + 2108];
        bytes[0..4].copy_from_slice(&7i32.to_le_bytes());
        bytes[20] = 1; // Group started flag follows five integers.
        bytes.extend_from_slice(&12345i32.to_le_bytes());
        let mut rd = crate::original_save::OriginalStreamReader::new(&bytes);
        rd.layout = NativeLocalLayout::Indexed;
        let group = SceneVm::read_cpp_group(&mut rd).unwrap();
        assert_eq!(group.order, 7);
        assert!(group.started);
        assert_eq!(rd.remaining().len(), 2108 + 4);
        let object = SceneVm::read_early_object(&mut rd).unwrap();
        assert!(!object.used);
        assert_eq!(rd.i32().unwrap(), 12345);
        assert!(rd.remaining().is_empty());
    }

    #[test]
    fn short_native_weather_and_selection_preserve_record_boundaries() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let mut object = vec![0u8; 1768];
        object[..4].copy_from_slice(&4i32.to_le_bytes());
        let mut w = OriginalStreamWriter::new();
        for (index, value) in [
            2i32, 7, 0, 3, 4, 5, 600, 700, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17,
        ]
        .into_iter()
        .enumerate()
        {
            let offset = 88 + index * 4;
            object[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        object[160..164].copy_from_slice(&42i32.to_le_bytes());
        w.push_raw(&object);
        w.push_i32(3);
        for i in 0..26 {
            w.push_i32(100 + i);
        }
        w.push_raw(&[1, 1, 0]);
        w.push_i32(2);
        for (kind, text) in [(0, "disabled"), (1, "choose")] {
            w.push_i32(3);
            w.push_str("base");
            w.push_str("filter");
            w.push_str(text);
            for value in [kind, 255, 17, 33, 0] {
                w.push_i32(value);
            }
        }
        w.push_i32(901);
        let bytes = w.into_inner();
        let mut rd = OriginalStreamReader::new(&bytes);
        rd.layout = NativeLocalLayout::ShortElements;
        let mut obj = SceneVm::read_short_object(&mut rd).unwrap();
        assert_eq!(obj.thumb_save_no, 42);
        assert_eq!(obj.weather_param.move_time, 600);
        assert_eq!(obj.weather_param.zoom_max, 17);
        obj.restruct_weather_work(1280, 720);
        assert_eq!(obj.weather_work.sub.len(), 7);
        let selection = SceneVm::read_short_btn_select(&mut rd).unwrap();
        assert!(selection.started && selection.appear_flag);
        assert_eq!(selection.cursor, 1);
        assert_eq!(selection.choices[1].text, "choose");
        assert_eq!(selection.choices[1].pos, (117, 134));
        let param = selection.saved_cur_param.unwrap();
        assert_eq!((param[19], param[20], param[27]), (-1, 119, 0));
        assert_eq!(rd.i32().unwrap(), 901);
        assert!(rd.remaining().is_empty());
        let mut truncated = OriginalStreamReader::new(&bytes[1768..bytes.len() - 5]);
        truncated.layout = NativeLocalLayout::ShortElements;
        assert!(SceneVm::read_short_btn_select(&mut truncated).is_err());
    }

    #[test]
    fn short_native_nested_returns_keep_the_saved_result_types() {
        let mut vm = test_vm();
        let mut root = vm.scene_base_call();
        root.return_scene_name = Some("caller".into());
        root.return_line_no = 51;
        let mut gosub = vm.scene_base_call();
        gosub.ret_form = vm.cfg.fm_int;
        gosub.return_scene_name = Some("caller".into());
        gosub.return_line_no = 237;
        let mut farcall = vm.scene_base_call();
        farcall.ret_form = vm.cfg.fm_str;
        let mut frames = vec![root, gosub, farcall];
        vm.normalize_short_call_returns(&mut frames);
        assert_eq!(frames[0].return_line_no, 51);
        assert_eq!(frames[1].return_line_no, 237);
        let saved_calls = frames[..2].to_vec();
        vm.call_stack = frames;
        vm.scene_stack.push(SceneExecFrame {
            stream: vm.stream.clone(),
            user_cmd_names: vm.user_cmd_names.clone(),
            call_cmd_names: vm.call_cmd_names.clone(),
            int_stack: Vec::new(),
            str_stack: Vec::new(),
            element_points: Vec::new(),
            call_stack: saved_calls,
            gosub_return_stack: Vec::new(),
            user_props: BTreeMap::new(),
            current_scene_no: None,
            current_scene_name: Some("caller".into()),
            current_line_no: 237,
            ret_form: vm.cfg.fm_str,
            excall_proc: false,
            frame_hook_proc: false,
        });
        assert!(
            vm.return_from_scene(vec![Value::Str("result".into())])
                .unwrap()
        );
        assert_eq!(vm.pop_str().unwrap(), "result");
        vm.exec_return(Vec::new()).unwrap();
        // The next POP after the outer GOSUB needs its default integer result.
        assert_eq!(vm.pop_int().unwrap(), 0);
        assert_eq!(vm.call_stack.len(), 1);
        assert!(vm.int_stack.is_empty() && vm.str_stack.is_empty());
    }

    #[test]
    fn short_native_backlog_has_one_speaker_name() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let mut w = OriginalStreamWriter::new();
        w.push_i32(1);
        w.push_bool(false);
        w.push_str("saved dialogue");
        w.push_str("speaker");
        w.push_i32(12);
        w.push_i32(34);
        w.push_extend_i32_list(&[123]);
        w.push_extend_i32_list(&[4]);
        w.push_i32(0);
        w.push_str("debug dialogue");
        w.push_i32(30);
        w.push_i32(3301);
        for value in [0, 0, 1] {
            w.push_i32(value);
        }
        w.push_bool(true);
        let bytes = w.into_inner();
        let mut rd = OriginalStreamReader::new(&bytes);
        rd.layout = NativeLocalLayout::ShortElements;
        let backlog = SceneVm::read_cpp_msg_back(&mut rd).unwrap();
        let entry = &backlog.history[0];
        assert_eq!(entry.msg_str, "saved dialogue");
        assert_eq!(entry.original_name, "speaker");
        assert_eq!(entry.disp_name, "speaker");
        assert_eq!((entry.pct_pos_x, entry.pct_pos_y), (12, 34));
        assert_eq!(entry.koe_no_list, vec![123]);
        assert_eq!(entry.debug_msg, "debug dialogue");
        assert_eq!((entry.scn_no, entry.line_no), (30, 3301));
        assert!(backlog.new_msg_flag);
        assert_eq!(backlog.history_insert_pos, 1);
        assert!(rd.remaining().is_empty());
        let mut truncated = OriginalStreamReader::new(&bytes[..bytes.len() - 1]);
        truncated.layout = NativeLocalLayout::ShortElements;
        assert!(SceneVm::read_cpp_msg_back(&mut truncated).is_err());
    }

    #[test]
    fn short_native_probe_and_settings_have_their_own_layout() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let mut vm = test_vm();
        let buttons = vm.mwnd_waku_btn_count();
        let mut w = OriginalStreamWriter::new();
        for value in [0, 20, 30] {
            w.push_i32(value);
        }
        w.push_padding(82); // Empty proc: 64-byte element and two bools.
        w.push_i32(0); // Proc stack.
        w.push_padding(3 * 64);
        let settings_offset = w.position();
        for value in [123, 4, 0, 77] {
            w.push_i32(value);
        }
        w.push_str("test title");
        w.push_padding(283 + buttons);
        let settings_end = w.position();
        w.push_padding(12 + 12 + 76); // Stacks, clocks, and syscom.
        for _ in 0..6 {
            w.push_fixed_i32_list(&[1, 2], 2);
        }
        let mut bytes = w.into_inner();
        assert_eq!(
            vm.detect_indexed_local_layout(&bytes),
            Some(NativeLocalLayout::ShortElements)
        );
        let mut rd = OriginalStreamReader::new(&bytes);
        rd.layout = NativeLocalLayout::ShortElements;
        rd.skip(settings_offset).unwrap();
        vm.read_short_local_settings(&mut rd).unwrap();
        assert_eq!(rd.remaining().len(), bytes.len() - settings_end);
        assert_eq!(vm.ctx.globals.script.cur_koe_no, 123);
        assert_eq!(vm.ctx.globals.script.cur_chr_no, 4);
        assert_eq!(vm.ctx.globals.syscom.current_save_scene_title, "test title");
        assert_eq!(vm.ctx.globals.script.auto_mode_min_wait, -1);
        bytes.pop();
        assert_eq!(vm.detect_indexed_local_layout(&bytes), None);
    }

    #[test]
    fn native_object_save_flags_follow_ini_order_and_ranges() {
        let mut vm = test_vm();
        vm.ctx.tables.gameexe = Some(siglus_assets::gameexe::GameexeConfig::from_text(
            "#OBJECT.000-255.SAVE = 1\n#OBJECT.250-255.SAVE = 0\n#OBJECT.252.SAVE = 1\n#OBJECT.252.USE = 0\n#OBJECT.254.SAVE = 1\n",
        ));
        assert!(vm.native_object_slot_saved(249));
        assert!(!vm.native_object_slot_saved(250));
        assert!(!vm.native_object_slot_saved(252));
        assert!(vm.native_object_slot_saved(254));
        assert!(!vm.native_object_slot_saved(255));
    }

    #[test]
    fn legacy_object_slots_follow_ini_filters_while_current_saves_keep_all_slots() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let mut vm = test_vm();
        vm.ctx.tables.gameexe = Some(siglus_assets::gameexe::GameexeConfig::from_text(
            "#OBJECT.001.USE = 0\n#OBJECT.002.SAVE = 0\n",
        ));
        for legacy in [true, false] {
            let mut w = OriginalStreamWriter::new();
            w.push_empty_fixed_array(); // groups
            w.push_fixed_items(&[0, 1, 2, 3], |w, &slot| {
                if legacy && !vm.native_object_slot_saved(slot) {
                    return;
                }
                let obj = runtime::globals::ObjectState {
                    object_type: 1,
                    file_name: Some(format!("slot-{slot}")),
                    ..Default::default()
                };
                let mut object_writer = OriginalStreamWriter::new();
                vm.write_cpp_object(&mut object_writer, &obj);
                // aetherkiri-overlay's GanState::write_save already emits the
                // 19-byte GAN work block on every save object.
                w.push_raw(&object_writer.into_inner());
            });
            w.push_empty_fixed_array(); // message windows
            vm.write_cpp_btn_select(&mut w, None);
            for _ in 0..3 {
                w.push_empty_fixed_array();
            } // worlds, effects, quakes
            w.push_i32(0x12345678);
            let bytes = w.into_inner();
            let mut rd = OriginalStreamReader::new(&bytes);
            rd.layout = if legacy {
                NativeLocalLayout::Legacy
            } else {
                NativeLocalLayout::Current
            };
            let (stage, _) = vm.read_cpp_stage(&mut rd, 0).unwrap();
            let slots = &stage.object_lists[&0];
            assert_eq!(slots.len(), 4);
            for (slot, obj) in slots.iter().enumerate() {
                if legacy && (slot == 1 || slot == 2) {
                    assert!(obj.file_name.is_none());
                } else {
                    assert_eq!(
                        obj.file_name.as_deref(),
                        Some(format!("slot-{slot}").as_str())
                    );
                }
            }
            assert_eq!(rd.i32().unwrap(), 0x12345678);
            assert!(rd.remaining().is_empty());
        }
    }

    #[test]
    fn legacy_backlog_detects_save_id_check_bytes_independently_of_font_fields() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        for check_flag in [true, false] {
            let mut w = OriginalStreamWriter::new();
            w.push_i32(2);
            for index in 0..2 {
                w.push_bool(false);
                w.push_str("saved message");
                w.push_str("speaker");
                w.push_str("display name");
                w.push_i32(0);
                w.push_i32(0);
                w.push_extend_i32_list(&[10 + index]);
                w.push_extend_i32_list(&[2]);
                w.push_i32(-1);
                w.push_str("debug text");
                w.push_i32(4);
                w.push_i32(100 + index as i32);
                w.push_tid_zero();
                if check_flag {
                    w.push_bool(true);
                }
            }
            for value in [0, 1, 1, 0] {
                w.push_i32(value);
            }
            let expected_remaining_start = w.position();
            w.push_len_bytes(&[1, 2, 3]);
            w.push_i32(1);
            w.push_len_bytes(&[4, 5]);
            w.push_i32(1);
            w.push_tid_zero();
            let bytes = w.into_inner();
            let mut rd = OriginalStreamReader::new(&bytes);
            rd.layout = NativeLocalLayout::Legacy;
            let state = SceneVm::read_cpp_msg_back_with_snapshot_tail(&mut rd).unwrap();
            assert_eq!(state.history_cnt, 2);
            assert_eq!(state.history[1].line_no, 101);
            assert_eq!(state.history[1].save_id_check_flag, check_flag);
            assert_eq!(rd.remaining(), &bytes[expected_remaining_start..]);
            let mut truncated = OriginalStreamReader::new(&bytes[..bytes.len() - 1]);
            truncated.layout = NativeLocalLayout::Legacy;
            assert!(SceneVm::read_cpp_msg_back_with_snapshot_tail(&mut truncated).is_err());
        }
    }



    #[test]
    fn native_time_wait_requires_down_up_and_returns_cancel_without_consuming_other_values() {
        use runtime::input::VmKey;
        let mut vm = test_vm();
        let raw = native_record(&vm, 20, &[], &[], true, false, false, 1000);
        vm.ctx.stack.push(Value::Int(77));
        vm.ctx.input.on_key_down(VmKey::Escape);
        assert!(!vm.poll_native_proc(&raw, false).unwrap());
        vm.ctx.input.on_key_up(VmKey::Escape);
        assert!(vm.poll_native_proc(&raw, true).unwrap());
        assert_eq!(vm.pop_int().unwrap(), -1);
        assert_eq!(vm.ctx.stack.pop().unwrap().as_i64(), Some(77));
        assert!(!vm.poll_native_proc(&raw, false).unwrap());
    }

    #[test]
    fn native_proc_import_accepts_proc49_and_keeps_full_record_validation() {
        let vm = test_vm();
        for kind in 0..=51 {
            let record = native_record(&vm, kind, &[], &[], false, false, false, 0);
            let result = SceneVm::native_proc_flow(vec![record]);
            if (10..=13).contains(&kind) {
                assert!(result.is_err(), "kind {kind}");
            } else {
                assert_eq!(result.unwrap().is_some(), kind != 0, "kind {kind}");
            }
        }
        for record in [vec![], vec![1, 0, 0, 0], vec![0; 146]] {
            assert!(SceneVm::native_proc_flow(vec![record]).is_err());
        }
    }

    #[test]
    fn proc49_refuses_to_substitute_a_selection_without_exact_backlog_target() {
        let mut vm = test_vm();
        let record = native_record(&vm, 49, &[], &[], false, false, false, 0);
        vm.ctx.globals.syscom.msg_back_load_tid = [0; 7];
        let error = vm.poll_native_proc(&record, false).unwrap_err();
        assert!(error.to_string().contains("no in-memory S_tid target"));
        assert!(vm.ctx.host_flow_snapshot.is_none());
    }

    #[test]
    fn backlog_message_materializes_the_exact_savepoint_id_and_prunes_by_history_order() {
        let mut vm = test_vm();
        let form = vm.ctx.ids.form_global_msgbk;
        let tid = [2026, 9, 9, 12, 34, 56, 789];
        let mut history = runtime::globals::MsgBackState::default();
        history.add_msg("before", "before", 1, 2);
        vm.ctx.globals.msgbk_forms.insert(form, history);
        vm.ctx.local_save_snapshot = Some(runtime::LocalSaveSnapshot {
            save_id: tid,
            append_dir: String::new(),
            append_name: String::new(),
            save_scene_title: "title".into(),
            save_msg: String::new(),
            save_full_msg: "before".into(),
            local_stream: vec![1, 2, 3],
            local_ex_stream: Vec::new(),
        });
        vm.ctx.mark_backlog_message();
        vm.materialize_pending_backlog_save();

        let state = &vm.ctx.globals.msgbk_forms[&form];
        let entry = &state.history[state.history_insert_pos];
        assert_eq!(entry.save_id, tid);
        assert!(entry.save_id_check_flag);
        assert_eq!(
            vm.ctx.backlog_saves.get(&tid).unwrap().local_stream,
            vec![1, 2, 3]
        );
        assert_eq!(vm.ctx.globals.script.msg_back_save_cntr, 1);

        // Clearing the native history immediately invalidates the associated
        // in-memory save map, just like tnm_remove_backlog_save().
        vm.ctx.request_backlog_clear();
        vm.drain_runtime_save_load_requests().unwrap();
        assert!(vm.ctx.backlog_saves.is_empty());
    }

    #[test]
    fn first_message_uses_a_pre_text_savepoint_for_backlog_restore() {
        let mut vm = test_vm();
        vm.ctx.current_scene_no = Some(1);
        vm.ctx.current_line_no = 10;
        assert!(runtime::forms::stage::prepare_current_mwnd_msg_block(
            &mut vm.ctx
        ));
        vm.drain_runtime_save_load_requests().unwrap();
        let save_id = vm.ctx.local_save_snapshot.as_ref().unwrap().save_id;
        let before_text = vm
            .ctx
            .local_save_snapshot
            .as_ref()
            .unwrap()
            .local_stream
            .clone();
        assert!(runtime::forms::stage::cd_text_current_mwnd(
            &mut vm.ctx,
            "first line",
            0
        ));
        vm.drain_runtime_save_load_requests().unwrap();
        let snapshot = vm.ctx.local_save_snapshot.as_ref().unwrap();
        assert_eq!(snapshot.local_stream, before_text);
        assert_eq!(snapshot.save_msg, "first line");
        assert_eq!(snapshot.save_full_msg, "first line");
        let form = vm.ctx.ids.form_global_msgbk;
        let history = &vm.ctx.globals.msgbk_forms[&form];
        let entry = &history.history[history.history_insert_pos];
        assert_eq!(entry.msg_str, "first line");
        assert_eq!(entry.save_id, save_id);
        assert_eq!(vm.ctx.backlog_saves[&save_id].local_stream, before_text);
    }

    #[test]
    fn native_audio_natural_return_is_delivered_once_and_keeps_unrelated_stack() {
        let mut vm = test_vm();
        let raw = native_record(&vm, 27, &[], &[], true, false, true, 0);
        vm.ctx.stack.push(Value::Int(88));
        assert!(vm.poll_native_proc(&raw, false).unwrap());
        assert_eq!(vm.pop_int().unwrap(), 0);
        assert_eq!(vm.ctx.stack.len(), 1);
        assert_eq!(vm.ctx.stack[0].as_i64(), Some(88));
        assert!(!vm.ctx.wait_poll());
        assert_eq!(vm.ctx.stack.len(), 1);
        assert!(vm.ctx.wait.pending_value.is_none());
    }

    #[test]
    fn native_object_event_restores_target_and_consumes_only_one_decision() {
        let mut vm = test_vm();
        let form = runtime::forms::stage::current_stage_form_id(&vm.ctx);
        let stage = vm.ctx.globals.stage_forms.entry(form).or_default();
        stage.ensure_object_list(1, 1);
        let object = &mut stage.object_lists.get_mut(&1).unwrap()[0];
        object.used = true;
        object
            .int_event_by_op_mut(&vm.ctx.ids, codes::ELM_OBJECT_X_EVE)
            .unwrap()
            .set_event(100, 1000, 0, 0, 0);
        let element = [
            codes::ELM_GLOBAL_FRONT,
            codes::ELM_STAGE_OBJECT,
            codes::ELM_ARRAY,
            0,
            codes::ELM_OBJECT_X_EVE,
        ];
        let raw = native_record(&vm, 38, &element, &[], true, false, true, 0);
        vm.ctx.stack.push(Value::Int(91));
        assert!(!vm.poll_native_proc(&raw, false).unwrap());
        vm.ctx
            .input
            .on_mouse_down(runtime::input::VmMouseButton::Left);
        vm.ctx
            .input
            .on_mouse_up(runtime::input::VmMouseButton::Left);
        assert!(vm.ctx.notify_movie_wait_down_up(1));
        assert!(vm.poll_native_proc(&raw, true).unwrap());
        assert_eq!(vm.pop_int().unwrap(), 1);
        assert_eq!(vm.ctx.stack[0].as_i64(), Some(91));
        assert!(!vm.ctx.input.vk_down_up_stock(0x01));
        let next = native_record(&vm, 20, &[], &[], true, false, false, 1000);
        assert!(!vm.poll_native_proc(&next, false).unwrap());
    }

    #[test]
    fn native_window_wait_restores_elapsed_work_without_overwriting_template() {
        let mut vm = test_vm();
        let form = runtime::forms::stage::current_stage_form_id(&vm.ctx);
        let stage = vm.ctx.globals.stage_forms.entry(form).or_default();
        stage.ensure_mwnd_list(1, 1);
        let mwnd = &mut stage.mwnd_lists.get_mut(&1).unwrap()[0];
        mwnd.open = true;
        mwnd.initialized_from_gameexe = true;
        mwnd.open_anime_type = 4;
        mwnd.open_anime_time = 2000;
        mwnd.time = 600;
        mwnd.saved_open_anime = Some((2, 1000, 100));
        let raw = native_record(
            &vm,
            22,
            &SceneVm::cpp_mwnd_element(1, Some(0)),
            &[],
            false,
            false,
            false,
            0,
        );
        assert!(!vm.poll_native_proc(&raw, false).unwrap());
        let state = vm.ctx.ui.saved_mwnd_animation_work((form, 1, 0)).unwrap();
        assert_eq!(state.1, 2);
        assert_eq!(state.2, 1000);
        assert!((500..800).contains(&state.3));
        vm.ctx.globals.skip_because_skip_trigger = true;
        assert!(vm.poll_native_proc(&raw, true).unwrap());
        let mwnd = &vm.ctx.globals.stage_forms[&form].mwnd_lists[&1][0];
        assert_eq!(mwnd.open_anime_type, 4);
        assert_eq!(mwnd.open_anime_time, 2000);
        assert_eq!(mwnd.saved_open_anime.unwrap().0, -1);
        let mut w = crate::original_save::OriginalStreamWriter::new();
        vm.write_cpp_mwnd(&mut w, mwnd);
        let bytes = w.into_inner();
        let restored =
            SceneVm::read_cpp_mwnd(&mut crate::original_save::OriginalStreamReader::new(&bytes))
                .unwrap();
        assert!(!restored.initialized_from_gameexe);
        assert!(restored.loaded_from_save);
        assert_eq!(restored.open_anime_type, 4);
        assert_eq!(restored.open_anime_time, 2000);
        assert_eq!(restored.saved_open_anime.unwrap().0, -1);
    }

    #[test]
    fn loaded_mwnd_rehydrates_font_and_buttons_without_resetting_saved_state() {
        use runtime::globals::{MwndGlyphState, MwndState};
        use runtime::tables::{MwndTemplate, WakuButtonTemplate, WakuTemplate};
        let mut vm = test_vm();
        vm.ctx.tables.mwnd_templates = vec![MwndTemplate {
            moji_size: 48,
            open_anime_type: 1,
            open_anime_time: 99,
            window_pos: (7, 8),
            waku_no: 0,
            ..Default::default()
        }];
        vm.ctx.tables.waku_templates = vec![WakuTemplate {
            icon_no: 12,
            buttons: vec![WakuButtonTemplate {
                pos_base: 3,
                pos: (45, 67),
                ..Default::default()
            }],
            ..Default::default()
        }];
        let saved = MwndState {
            open: true,
            window_appear: true,
            window_pos: Some((123, 456)),
            window_size: Some((0, 0)),
            window_moji_cnt: Some((24, 3)),
            message_pos: Some((5, 6)),
            cursor_pos: (40, 50),
            msg_text: "文".into(),
            default_moji_size: 31,
            glyphs: vec![MwndGlyphState {
                code: '文' as i32,
                ch: '文',
                size: 31,
                x: 20,
                appeared: true,
                ..Default::default()
            }],
            open_anime_type: 4,
            open_anime_time: 2000,
            time: 600,
            saved_open_anime: Some((2, 1000, 100)),
            ..Default::default()
        };
        let mut w = crate::original_save::OriginalStreamWriter::new();
        vm.write_cpp_mwnd(&mut w, &saved);
        let bytes = w.into_inner();
        let restored =
            SceneVm::read_cpp_mwnd(&mut crate::original_save::OriginalStreamReader::new(&bytes))
                .unwrap();
        let form = runtime::forms::stage::current_stage_form_id(&vm.ctx);
        vm.ctx
            .globals
            .stage_forms
            .entry(form)
            .or_default()
            .mwnd_lists
            .insert(1, vec![restored]);
        vm.restore_runtime_bindings_after_load();
        let m = &vm.ctx.globals.stage_forms[&form].mwnd_lists[&1][0];
        assert!(m.initialized_from_gameexe && !m.loaded_from_save && m.open);
        assert_eq!(m.default_moji_size, 48);
        assert_eq!(m.moji_size, Some(31));
        assert_eq!(m.button_list.len(), 1);
        assert_eq!(m.waku_button_layout, vec![(3, 45, 67)]);
        assert_eq!(m.icon_no, 12);
        assert_eq!(m.window_pos, Some((123, 456)));
        assert_eq!(m.window_size, None);
        assert_eq!(m.cursor_pos, (40, 50));
        assert_eq!(m.message_pos, Some((5, 6)));
        assert_eq!(m.glyphs[0].x, 20);
        assert_eq!((m.open_anime_type, m.open_anime_time), (4, 2000));
        assert_eq!(m.saved_open_anime, Some((2, 1000, 100)));
        let raw = native_record(
            &vm,
            22,
            &SceneVm::cpp_mwnd_element(1, Some(0)),
            &[],
            false,
            false,
            false,
            0,
        );
        assert!(!vm.poll_native_proc(&raw, false).unwrap());
        let work = vm.ctx.ui.saved_mwnd_animation_work((form, 1, 0)).unwrap();
        assert_eq!((work.1, work.2), (2, 1000));
        assert!((500..800).contains(&work.3));
    }

    #[test]
    fn call_prop_bit_views_share_words_for_assign_and_commands() {
        use crate::runtime::forms::codes::*;
        for (selector, bits) in [
            (ELM_INTLIST_BIT, 1),
            (ELM_INTLIST_BIT2, 2),
            (ELM_INTLIST_BIT4, 4),
            (ELM_INTLIST_BIT8, 8),
            (ELM_INTLIST_BIT16, 16),
        ] {
            let mut vm = test_vm();
            let frame = vm.call_stack.len() - 1;
            let mut prop = CallProp {
                prop_id: 0,
                form: FM_INTLIST,
                decl_size: 2,
                element: vec![constants::elm::create(
                    constants::elm::OWNER_CALL_PROP,
                    0,
                    0,
                )],
                value: CallPropValue::IntList(vec![0, 0]),
            };
            let index = 32 / bits;
            SceneVm::assign_call_prop_result(
                &mut prop,
                &[selector, ELM_ARRAY, index],
                Value::Int(-1),
            )
            .unwrap();
            let CallPropValue::IntList(ref words) = prop.value else {
                panic!()
            };
            assert_eq!(words, &[0, (1 << bits) - 1]);
            vm.call_stack[frame].user_props.push(prop);
            vm.exec_call_prop_command(
                frame,
                0,
                &[selector, ELM_INTLIST_GET_SIZE],
                0,
                FM_INT as i32,
                &[],
            )
            .unwrap();
            assert_eq!(vm.pop_int().unwrap(), 64 / bits);
            vm.exec_call_prop_command(
                frame,
                0,
                &[selector, ELM_INTLIST_SETS],
                0,
                FM_VOID as i32,
                &[Value::Int(0), Value::Int(1), Value::Int(1)],
            )
            .unwrap();
            vm.exec_call_prop_command(frame, 0, &[selector, ELM_ARRAY, 1], 0, FM_INT as i32, &[])
                .unwrap();
            assert_eq!(vm.pop_int().unwrap(), 1);
            vm.exec_call_prop_command(
                frame,
                0,
                &[selector, ELM_INTLIST_CLEAR],
                0,
                FM_VOID as i32,
                &[Value::Int(0), Value::Int(1)],
            )
            .unwrap();
            vm.exec_call_prop_command(
                frame,
                0,
                &[selector, ELM_ARRAY, 0],
                1,
                FM_VOID as i32,
                &[Value::Int(1)],
            )
            .unwrap();
            let CallPropValue::IntList(ref words) = vm.call_stack[frame].user_props[0].value else {
                panic!()
            };
            assert_eq!(words, &[1, (1 << bits) - 1]);
            // Out-of-range and negative bit writes must not resize or alias word zero.
            let prop = &mut vm.call_stack[frame].user_props[0];
            SceneVm::assign_call_prop_result(prop, &[selector, ELM_ARRAY, -1], Value::Int(0))
                .unwrap();
            SceneVm::assign_call_prop_result(
                prop,
                &[selector, ELM_ARRAY, 64 / bits],
                Value::Int(1),
            )
            .unwrap();
            let CallPropValue::IntList(ref words) = prop.value else {
                panic!()
            };
            assert_eq!(words, &[1, (1 << bits) - 1]);
        }
    }

    #[test]
    fn object_save_preserves_weather_gan_button_and_child_alignment() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let vm = test_vm();
        let mut obj = runtime::globals::ObjectState::default();
        obj.object_type = 4;
        obj.weather_param.scale_x = 731;
        obj.weather_param.scale_y = 1234;
        obj.weather_param.active_time = 9876;
        obj.weather_param.real_time_flag = true;
        obj.thumb_save_no = 37;
        obj.button.enabled = true;
        obj.button.group_no = 9;
        obj.gan_file = Some("animation".into());
        obj.gan.start_anm(2, true, true);
        obj.gan.next_anm(3, true, false);
        obj.gan.pause_anm();
        obj.runtime
            .child_objects
            .push(runtime::globals::ObjectState::default());
        let mut w = OriginalStreamWriter::new();
        vm.write_cpp_object(&mut w, &obj);
        let data = w.into_inner();
        let mut rd = OriginalStreamReader::new(&data);
        let restored = SceneVm::read_cpp_object(&mut rd).unwrap();
        assert!(rd.remaining().is_empty());
        assert_eq!(
            (
                restored.weather_param.scale_x,
                restored.weather_param.scale_y,
                restored.weather_param.active_time,
                restored.weather_param.real_time_flag
            ),
            (731, 1234, 9876, true)
        );
        assert_eq!(restored.thumb_save_no, 37);
        assert_eq!(restored.button.group_idx(), Some(9));
        assert_eq!(restored.runtime.child_objects.len(), 1);
        let mut second = OriginalStreamWriter::new();
        vm.write_cpp_object(&mut second, &restored);
        assert_eq!(second.into_inner(), data);
    }

    #[test]
    fn orbit_save_round_trip_keeps_motion_phase() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let vm = test_vm();
        let mut world = runtime::globals::WorldState::new(2);
        world.camera_eye_xz_eve.cur_time = 311;
        world.camera_eye_xz_eve.end_time = 1000;
        world.camera_eye_xz_eve.delay_time = 17;
        world.camera_eye_xz_eve.loop_type = 2;
        world.camera_eye_xz_eve.speed_type = 1;
        world.order = 99;
        let mut w = OriginalStreamWriter::new();
        vm.write_cpp_world(&mut w, &world, true);
        let data = w.into_inner();
        assert_eq!(data.len(), 444);
        let mut rd = OriginalStreamReader::new(&data);
        let restored = SceneVm::read_cpp_world(&mut rd, 2, true).unwrap();
        let orbit = restored.camera_eye_xz_eve;
        assert_eq!(
            (
                orbit.cur_time,
                orbit.end_time,
                orbit.delay_time,
                orbit.loop_type,
                orbit.speed_type
            ),
            (311, 1000, 17, 2, 1)
        );
        assert_eq!(restored.order, 99);
        assert!(rd.remaining().is_empty());
    }

    #[test]
    fn legacy_rust_stage_is_detected_without_mutating_failed_reader() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let vm = test_vm();
        let mut obj = runtime::globals::ObjectState::default();
        obj.object_type = 4;
        obj.thumb_save_no = 27;
        let mut object_writer = OriginalStreamWriter::new();
        vm.write_cpp_object(&mut object_writer, &obj);
        let mut object = object_writer.into_inner();
        // Legacy layout had only the GAN name followed immediately by children.
        let gan_state = object.len() - 4 - 19;
        object.drain(gan_state..gan_state + 19);
        // 24 parameter ints precede the weather POD (21 ints + bool).
        object.drain(24 * 4 + 85..24 * 4 + 88);
        let mut world_writer = OriginalStreamWriter::new();
        vm.write_cpp_world(&mut world_writer, &runtime::globals::WorldState::new(0), true);
        let mut world = world_writer.into_inner();
        world.drain(408..428);
        let mut w = OriginalStreamWriter::new();
        w.push_fixed_items::<i32, _>(&[], |_, _| unreachable!());
        w.push_fixed_items(&[object], |w, bytes| w.push_raw(bytes));
        w.push_fixed_items::<i32, _>(&[], |_, _| unreachable!());
        vm.write_cpp_btn_select(&mut w, None);
        w.push_fixed_items(&[world], |w, bytes| w.push_raw(bytes));
        w.push_fixed_items::<i32, _>(&[], |_, _| unreachable!());
        w.push_fixed_items::<i32, _>(&[], |_, _| unreachable!());
        let data = w.into_inner();
        let mut rd = OriginalStreamReader::new(&data);
        let (stage, _) = vm.read_cpp_stage(&mut rd, 1).unwrap();
        assert!(rd.legacy_object_layout);
        assert!(rd.remaining().is_empty());
        assert_eq!(stage.object_lists[&1][0].thumb_save_no, 27);
        assert_eq!(stage.world_lists[&1][0].camera_eye_xz_eve.loop_type, -1);
    }

    #[test]
    fn menu_arrows_skip_disabled_buttons_and_enter_decides_the_focus() {
        use crate::runtime::forms::{codes, excall};
        use crate::runtime::input::VmKey;

        for (compatibility, overlap) in [(false, false), (true, false), (true, true)] {
            let mut vm = test_vm();
            vm.exec_command(
                vec![codes::ELM_GLOBAL_EXCALL, codes::ELM_EXCALL_ALLOC],
                0,
                vm.cfg.fm_void,
                &mut vec![],
            )
            .unwrap();
            vm.ctx.excall_state.ex_call_flag = true;
            vm.ctx.screen_w = 640;
            vm.ctx.screen_h = 480;

            for (index, y) in [(0, 40), (1, 112), (2, if overlap { 40 } else { 184 })] {
                let mut object = vec![
                    codes::ELM_GLOBAL_EXCALL,
                    codes::ELM_EXCALL_FRONT,
                    codes::ELM_STAGE_OBJECT,
                    ELM_ARRAY,
                    index,
                    codes::ELM_OBJECT_CREATE_RECT,
                ];
                vm.exec_command(
                    object.clone(),
                    2,
                    vm.cfg.fm_void,
                    &mut [0, 0, 120, 40, 255, 255, 255, 255, 1, 40, y]
                        .into_iter()
                        .map(Value::Int)
                        .collect(),
                )
                .unwrap();
                *object.last_mut().unwrap() = codes::ELM_OBJECT_SET_BUTTON;
                vm.exec_command(
                    object.clone(),
                    2,
                    vm.cfg.fm_void,
                    &mut [i64::from(index) + 1, 0, 15, -1]
                        .into_iter()
                        .map(Value::Int)
                        .collect(),
                )
                .unwrap();
                if index == 1 {
                    *object.last_mut().unwrap() = codes::ELM_OBJECT_SET_BUTTON_STATE_DISABLE;
                    vm.exec_command(object, 0, vm.cfg.fm_void, &mut vec![])
                        .unwrap();
                }
            }

            vm.exec_command(
                vec![
                    codes::ELM_GLOBAL_EXCALL,
                    codes::ELM_EXCALL_FRONT,
                    codes::STAGE_ELM_OBJBTNGROUP,
                    ELM_ARRAY,
                    0,
                    constants::GROUP_START,
                ],
                0,
                vm.cfg.fm_void,
                &mut vec![],
            )
            .unwrap();
            let form = excall::tick_targets(&vm.ctx).stage_form_id;
            let send = |vm: &mut SceneVm<'_>, key: VmKey, down: bool| {
                if compatibility {
                    if down {
                        vm.ctx.on_compatibility_key_down(key);
                    } else {
                        vm.ctx.on_key_up(key);
                    }
                } else if down {
                    vm.ctx.on_key_down(key);
                } else {
                    vm.ctx.on_key_up(key);
                }
            };
            if !compatibility {
                send(&mut vm, VmKey::ArrowDown, true);
                assert_eq!(
                    vm.ctx.globals.stage_forms[&form].group_lists[&1][0].hit_button_no, -1,
                    "physical keyboard arrows must not hijack script KEY_OP"
                );
                assert!(vm.ctx.input.vk_down_stock(0x28));
                continue;
            }
            send(&mut vm, VmKey::ArrowDown, true);
            assert_eq!(
                vm.ctx.globals.stage_forms[&form].group_lists[&1][0].hit_button_no,
                if overlap { 3 } else { 1 }
            );
            send(&mut vm, VmKey::ArrowDown, false);
            if !overlap {
                send(&mut vm, VmKey::ArrowDown, true);
                assert_eq!(
                    vm.ctx.globals.stage_forms[&form].group_lists[&1][0].hit_button_no,
                    3
                );
                send(&mut vm, VmKey::ArrowDown, false);
            }
            send(&mut vm, VmKey::Enter, true);
            send(&mut vm, VmKey::Enter, false);
            assert_eq!(
                vm.ctx.globals.stage_forms[&form].group_lists[&1][0].decided_button_no,
                3
            );
        }
    }

    #[test]
    fn mwnd_selection_takes_priority_over_stage_buttons_on_gamepad() {
        use crate::runtime::forms::{codes, excall};
        use crate::runtime::globals::{MwndSelectionChoice, MwndSelectionState};
        use crate::runtime::input::VmKey;

        let mut vm = test_vm();
        vm.exec_command(
            vec![codes::ELM_GLOBAL_EXCALL, codes::ELM_EXCALL_ALLOC],
            0,
            vm.cfg.fm_void,
            &mut vec![],
        )
        .unwrap();
        vm.ctx.excall_state.ex_call_flag = true;
        vm.ctx.screen_w = 640;
        vm.ctx.screen_h = 480;

        let mut object = vec![
            codes::ELM_GLOBAL_EXCALL,
            codes::ELM_EXCALL_FRONT,
            codes::ELM_STAGE_OBJECT,
            ELM_ARRAY,
            0,
            codes::ELM_OBJECT_CREATE_RECT,
        ];
        vm.exec_command(
            object.clone(),
            2,
            vm.cfg.fm_void,
            &mut [0, 0, 120, 40, 255, 255, 255, 255, 1, 40, 40]
                .into_iter()
                .map(Value::Int)
                .collect(),
        )
        .unwrap();
        *object.last_mut().unwrap() = codes::ELM_OBJECT_SET_BUTTON;
        vm.exec_command(
            object,
            2,
            vm.cfg.fm_void,
            &mut [1, 0, 15, -1].into_iter().map(Value::Int).collect(),
        )
        .unwrap();
        vm.exec_command(
            vec![
                codes::ELM_GLOBAL_EXCALL,
                codes::ELM_EXCALL_FRONT,
                codes::STAGE_ELM_OBJBTNGROUP,
                ELM_ARRAY,
                0,
                constants::GROUP_START,
            ],
            0,
            vm.cfg.fm_void,
            &mut vec![],
        )
        .unwrap();

        let form = excall::tick_targets(&vm.ctx).stage_form_id;
        let stage = vm.ctx.globals.stage_forms.get_mut(&form).unwrap();
        stage.ensure_mwnd_list(0, 1);
        let mwnd = &mut stage.mwnd_lists.get_mut(&0).unwrap()[0];
        mwnd.open = true;
        mwnd.selection = Some(MwndSelectionState {
            choices: vec![
                MwndSelectionChoice {
                    text: "One".into(),
                    kind: 1,
                    ..Default::default()
                },
                MwndSelectionChoice {
                    text: "Two".into(),
                    kind: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        vm.ctx.globals.focused_stage_mwnd = Some((form, 0, 0));

        assert!(!vm.ctx.on_compatibility_key_down(VmKey::ArrowDown));
        assert_eq!(
            vm.ctx.globals.stage_forms[&form].group_lists[&1][0].hit_button_no, -1,
            "stage button must not steal focus during mwnd selection"
        );
        assert_eq!(
            vm.ctx.globals.stage_forms[&form].mwnd_lists[&0][0]
                .selection
                .as_ref()
                .unwrap()
                .cursor,
            1
        );
    }

    #[test]
    fn user_prop_strlist_resize_and_get_size_are_not_silently_ignored() {
        let mut vm = test_vm();
        let prop_id = 0u16;
        let mut cell = UserPropCell::new(
            vm.cfg.fm_strlist,
            vm.default_user_prop_element(prop_id, vm.cfg.fm_strlist),
        );
        cell.str_list.clear();
        vm.user_props.insert(prop_id, cell);

        assert!(
            vm.exec_user_prop_list_command(
                prop_id,
                &[ELM_STRLIST_RESIZE],
                0,
                vm.cfg.fm_void,
                &[Value::Int(1)],
            )
            .expect("STRLIST.RESIZE")
        );
        assert_eq!(vm.user_props[&prop_id].str_list.len(), 1);

        assert!(vm
            .exec_user_prop_list_command(
                prop_id,
                &[ELM_STRLIST_GET_SIZE],
                0,
                vm.cfg.fm_int,
                &[],
            )
            .expect("STRLIST.GET_SIZE"));
        assert_eq!(vm.pop_int().expect("STRLIST size"), 1);
    }

    #[test]
    fn user_prop_intlist_resize_and_get_size_are_not_silently_ignored() {
        let mut vm = test_vm();
        let prop_id = 1u16;
        let mut cell = UserPropCell::new(
            vm.cfg.fm_intlist,
            vm.default_user_prop_element(prop_id, vm.cfg.fm_intlist),
        );
        cell.int_list.clear();
        vm.user_props.insert(prop_id, cell);

        assert!(
            vm.exec_user_prop_list_command(
                prop_id,
                &[ELM_INTLIST_RESIZE],
                0,
                vm.cfg.fm_void,
                &[Value::Int(1)],
            )
            .expect("INTLIST.RESIZE")
        );
        assert_eq!(vm.user_props[&prop_id].int_list.len(), 1);

        assert!(vm
            .exec_user_prop_list_command(
                prop_id,
                &[ELM_INTLIST_GET_SIZE],
                0,
                vm.cfg.fm_int,
                &[],
            )
            .expect("INTLIST.GET_SIZE"));
        assert_eq!(vm.pop_int().expect("INTLIST size"), 1);
    }

    #[test]
    fn negative_user_prop_list_index_does_not_replace_the_list_root() {
        let mut vm = test_vm();
        let prop_id = 0u16;
        let mut cell = UserPropCell::new(
            vm.cfg.fm_strlist,
            vm.default_user_prop_element(prop_id, vm.cfg.fm_strlist),
        );
        cell.str_list = vec!["keep".to_string()];
        vm.user_props.insert(prop_id, cell);

        let head = constants::elm::create(constants::elm::OWNER_USER_PROP, 0, prop_id as i32);
        vm.exec_assign(
            vec![head, ELM_ARRAY, -1],
            1,
            Value::Str("wrong".to_string()),
        )
        .expect("negative list assignment");

        let cell = &vm.user_props[&prop_id];
        assert_eq!(cell.form, vm.cfg.fm_strlist);
        assert_eq!(cell.str_list, vec!["keep".to_string()]);
    }

    #[test]
    fn name_waku_save_record_round_trips_independently_of_message_waku() {
        let vm = test_vm();
        let mut m = runtime::globals::MwndState::default();
        m.msg_waku_no = Some(1);
        m.waku_file = "msg_frame".to_string();
        m.filter_file = "msg_filter".to_string();
        m.filter_margin = Some((9, 9, 9, 9));
        m.filter_color = Some((1, 2, 3, 4));
        m.name_waku_no = Some(4);
        m.name_waku_file = "name_frame".to_string();
        m.name_filter_file = "name_filter".to_string();
        m.name_filter_margin = Some((5, 6, 7, 8));
        m.name_filter_color = Some((20, 30, 40, 50));
        m.name_filter_config_color = true;
        m.name_filter_config_tr = false;

        let mut w = crate::original_save::OriginalStreamWriter::new();
        vm.write_cpp_mwnd_waku(&mut w, &m, false);
        vm.write_cpp_mwnd_waku(&mut w, &m, true);
        let data = w.into_inner();
        let mut rd = crate::original_save::OriginalStreamReader::new(&data);
        let mut restored = runtime::globals::MwndState::default();
        SceneVm::read_cpp_mwnd_waku(&mut rd, &mut restored, false).expect("read message waku");
        SceneVm::read_cpp_mwnd_waku(&mut rd, &mut restored, true).expect("read name waku");

        assert_eq!(restored.msg_waku_no, Some(1));
        assert_eq!(restored.waku_file, "msg_frame");
        assert_eq!(restored.filter_margin, Some((9, 9, 9, 9)));
        assert_eq!(restored.filter_color, Some((1, 2, 3, 4)));
        assert_eq!(restored.name_waku_no, Some(4));
        assert_eq!(restored.name_waku_file, "name_frame");
        assert_eq!(restored.name_filter_file, "name_filter");
        assert_eq!(restored.name_filter_margin, Some((5, 6, 7, 8)));
        assert_eq!(restored.name_filter_color, Some((20, 30, 40, 50)));
        assert!(restored.name_filter_config_color);
        assert!(!restored.name_filter_config_tr);
    }

    #[test]
    fn absent_name_frame_keeps_the_negative_sentinel_across_saves() {
        let vm = test_vm();
        let m = runtime::globals::MwndState::default();
        let mut w = crate::original_save::OriginalStreamWriter::new();
        vm.write_cpp_mwnd_waku(&mut w, &m, true);
        let data = w.into_inner();
        let mut rd = crate::original_save::OriginalStreamReader::new(&data);
        let mut restored = runtime::globals::MwndState::default();
        SceneVm::read_cpp_mwnd_waku(&mut rd, &mut restored, true).expect("read name waku");
        assert_eq!(restored.name_waku_no, None);
        assert!(restored.name_waku_file.is_empty());
    }
}

#[cfg(test)]
mod call_frame_save_metadata_tests {
    use super::*;
    use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
    use crate::scene_stream::SceneStream;
    use std::path::PathBuf;

    fn scene_chunk(code: &[u8]) -> Vec<u8> {
        const HEADER_WORDS: usize = 33;
        const HEADER_SIZE: i32 = (HEADER_WORDS * 4) as i32;
        let mut words = [0i32; HEADER_WORDS];
        let data_end = HEADER_SIZE + code.len() as i32;
        for idx in [
            0usize, 1, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 27, 29, 31,
        ] {
            words[idx] = if idx == 0 { HEADER_SIZE } else { data_end };
        }
        words[1] = HEADER_SIZE;
        words[2] = code.len() as i32;
        let mut out = Vec::with_capacity(data_end as usize);
        for word in words {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out.extend_from_slice(code);
        out
    }

    fn empty_scene_chunk() -> Vec<u8> {
        scene_chunk(&[])
    }

    #[test]
    fn call_frame_round_trip_keeps_caller_lexer_metadata() {
        let chunk = Box::leak(empty_scene_chunk().into_boxed_slice());
        let stream = SceneStream::new(chunk).expect("empty scene stream");
        let vm = SceneVm::new(stream, CommandContext::new(PathBuf::from(".")));
        let frame = CallFrame {
            return_pc: 0x1234,
            return_scene_no: Some(7),
            return_scene_name: Some("caller_scene".to_string()),
            return_line_no: 2605,
            ret_form: vm.cfg.fm_void,
            return_override: None,
            excall_proc: false,
            frame_action_proc: false,
            arg_cnt: 0,
            delayed_ret_form: None,
            user_props: Vec::new(),
            int_args: Vec::new(),
            str_args: Vec::new(),
        };
        let mut writer = OriginalStreamWriter::new();
        vm.write_cpp_call_frame(&mut writer, &frame);
        let bytes = writer.into_inner();
        let mut reader = OriginalStreamReader::new(&bytes);
        let restored = vm.read_cpp_call_frame(&mut reader).expect("call frame");
        assert_eq!(restored.return_pc, 0x1234);
        assert_eq!(restored.return_scene_name.as_deref(), Some("caller_scene"));
        assert_eq!(restored.return_line_no, 2605);
    }

    #[test]
    fn flattened_scene_caller_keeps_the_exact_lexer_continuation() {
        let chunk = Box::leak(scene_chunk(&vec![CD_NONE; 0x80]).into_boxed_slice());
        let mut caller_stream = SceneStream::new(chunk).expect("caller scene stream");
        caller_stream.set_prg_cntr(0x52).unwrap();
        let active_stream = SceneStream::new(chunk).expect("active scene stream");
        let mut vm = SceneVm::new(active_stream, CommandContext::new(PathBuf::from(".")));
        vm.current_scene_no = Some(2);
        vm.current_scene_name = Some("child".to_string());
        vm.current_line_no = 200;
        let active_frame = vm.scene_base_call();
        vm.call_stack = vec![active_frame];

        let mut stale_caller = vm.scene_base_call();
        stale_caller.return_pc = 0;
        stale_caller.return_scene_no = Some(99);
        stale_caller.return_scene_name = Some("stale".to_string());
        stale_caller.return_line_no = 999;
        vm.scene_stack.push(SceneExecFrame {
            user_cmd_names: caller_stream.scn_cmd_name_map.clone(),
            call_cmd_names: Arc::new(HashMap::new()),
            stream: caller_stream,
            int_stack: Vec::new(),
            str_stack: Vec::new(),
            element_points: Vec::new(),
            call_stack: vec![stale_caller],
            gosub_return_stack: Vec::new(),
            user_props: BTreeMap::new(),
            current_scene_no: Some(1),
            current_scene_name: Some("caller".to_string()),
            current_line_no: 36,
            ret_form: vm.cfg.fm_int,
            excall_proc: true,
            frame_hook_proc: false,
        });

        let flattened = vm.flattened_call_stack_for_save();
        assert_eq!(flattened.len(), 2);
        assert_eq!(flattened[0].return_pc, 0x52);
        assert_eq!(flattened[0].return_scene_no, Some(1));
        assert_eq!(flattened[0].return_scene_name.as_deref(), Some("caller"));
        assert_eq!(flattened[0].return_line_no, 36);
        assert_eq!(flattened[0].ret_form, vm.cfg.fm_int);
        assert_eq!(flattened[1].return_scene_name.as_deref(), Some("child"));
    }

    #[test]
    fn call_stack_controls_keep_the_active_lexer_and_restore_the_retained_caller() {
        use crate::runtime::forms::codes::{
            ELM_GLOBAL_DEL_CALL_STACK, ELM_GLOBAL_GET_CALL_STACK_CNT, ELM_GLOBAL_INIT_CALL_STACK,
            ELM_GLOBAL_SET_CALL_STACK_CNT,
        };

        let code = Box::leak(scene_chunk(&[CD_NONE; 0x40]).into_boxed_slice());
        let mut caller_stream = SceneStream::new(code).unwrap();
        caller_stream.set_prg_cntr(0x26).unwrap();
        let mut child_stream = SceneStream::new(code).unwrap();
        child_stream.set_prg_cntr(0x31).unwrap();
        let mut vm = SceneVm::new(child_stream, CommandContext::new(PathBuf::from(".")));
        vm.current_scene_name = Some("child".into());
        vm.current_line_no = 70;
        let mut parent = vm.scene_base_call();
        parent.return_pc = 0x12;
        parent.return_line_no = 20;
        parent.ret_form = vm.cfg.fm_int;
        let mut subroutine = vm.scene_base_call();
        subroutine.int_args = vec![51];
        vm.scene_stack.push(SceneExecFrame {
            user_cmd_names: caller_stream.scn_cmd_name_map.clone(),
            call_cmd_names: Arc::new(HashMap::new()),
            stream: caller_stream,
            int_stack: Vec::new(),
            str_stack: Vec::new(),
            element_points: Vec::new(),
            call_stack: vec![parent, subroutine],
            gosub_return_stack: Vec::new(),
            user_props: BTreeMap::new(),
            current_scene_no: Some(0),
            current_scene_name: Some("parent".into()),
            current_line_no: 45,
            ret_form: vm.cfg.fm_void,
            excall_proc: false,
            frame_hook_proc: false,
        });
        vm.call_stack = vec![vm.scene_base_call()];
        let void = vm.cfg.fm_void;
        let int = vm.cfg.fm_int;
        vm.exec_command(vec![ELM_GLOBAL_GET_CALL_STACK_CNT], 0, int, &mut vec![]).unwrap();
        assert_eq!(vm.int_stack.pop(), Some(3));
        vm.exec_command(vec![ELM_GLOBAL_SET_CALL_STACK_CNT], 0, void, &mut vec![Value::Int(8)]).unwrap();
        assert_eq!(vm.call_stack_depth(), 3);
        vm.exec_command(vec![ELM_GLOBAL_DEL_CALL_STACK], 0, void, &mut vec![Value::Int(1)]).unwrap();
        assert_eq!(vm.call_stack_depth(), 2);
        assert_eq!(vm.call_stack[0].int_args, [51]);
        assert_eq!(vm.current_scene_name(), Some("child"));
        assert_eq!(vm.current_line_no(), 70);
        assert_eq!(vm.stream.get_prg_cntr(), 0x31);
        assert!(vm.return_from_scene(vec![Value::Int(7)]).unwrap());
        assert_eq!(vm.current_scene_name(), Some("parent"));
        assert_eq!(vm.current_line_no(), 20);
        assert_eq!(vm.stream.get_prg_cntr(), 0x12);
        assert_eq!(vm.int_stack.pop(), Some(7));

        vm.call_stack.push(vm.scene_base_call());
        vm.exec_command(vec![ELM_GLOBAL_SET_CALL_STACK_CNT], 0, void, &mut vec![Value::Int(0)]).unwrap();
        assert_eq!(vm.call_stack_depth(), 2);
        vm.exec_command(vec![ELM_GLOBAL_INIT_CALL_STACK], 0, void, &mut vec![]).unwrap();
        assert_eq!(vm.call_stack_depth(), 1);
    }

    #[test]
    fn legacy_farcall_matcher_returns_after_the_unique_scene_call() {
        let mut code = vec![CD_NONE, CD_NONE];
        code.push(CD_ELM_POINT);
        code.push(CD_PUSH);
        code.extend_from_slice(&10i32.to_le_bytes());
        code.extend_from_slice(&5i32.to_le_bytes());
        code.push(CD_PUSH);
        code.extend_from_slice(&20i32.to_le_bytes());
        code.extend_from_slice(&7i32.to_le_bytes());
        code.push(CD_COMMAND);
        code.extend_from_slice(&0i32.to_le_bytes());
        code.extend_from_slice(&1i32.to_le_bytes());
        code.extend_from_slice(&20i32.to_le_bytes());
        code.extend_from_slice(&0i32.to_le_bytes());
        code.extend_from_slice(&10i32.to_le_bytes());
        code.push(CD_POP);

        assert_eq!(
            canonical_farcall_return_pcs(&code, 10, 20, 5, |string_id| string_id == 7),
            vec![(42, 10)]
        );
        assert!(canonical_farcall_return_pcs(&code, 10, 20, 5, |_| false).is_empty());
    }

    #[test]
    fn cpp_object_round_trip_preserves_button_group_no() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let chunk = Box::leak(scene_chunk(&[]).into_boxed_slice());
        let stream = SceneStream::new(chunk).expect("empty scene stream");
        let vm = SceneVm::new(stream, CommandContext::new(PathBuf::from(".")));

        let mut obj = runtime::globals::ObjectState::default();
        obj.used = true;
        obj.object_type = 2;
        obj.file_name = Some("__sys_map_cbtn02".to_string());
        obj.button.enabled = true;
        obj.button.button_no = 2;
        obj.button.group_no = 0;
        obj.button.action_no = 1;

        let mut writer = OriginalStreamWriter::new();
        vm.write_cpp_object_in_stage(&mut writer, &obj, 1);
        let bytes = writer.into_inner();
        let mut reader = OriginalStreamReader::new(&bytes);
        let restored = SceneVm::read_cpp_object(&mut reader).expect("restored object");
        assert!(restored.button.enabled);
        assert_eq!(restored.button.button_no, 2);
        assert_eq!(restored.button.group_no, 0);
        assert_eq!(restored.button.group_idx(), Some(0));

        use runtime::forms::codes::{ELM_ARRAY, ELM_UP, FORM_GLOBAL_STAGE, STAGE_ELM_OBJBTNGROUP};
        for group_element in [
            vec![
                FORM_GLOBAL_STAGE as i32,
                ELM_ARRAY,
                0,
                STAGE_ELM_OBJBTNGROUP,
                ELM_ARRAY,
                3,
            ],
            vec![ELM_UP, ELM_UP, STAGE_ELM_OBJBTNGROUP, ELM_ARRAY, 3],
        ] {
            obj.button.set_group_element(group_element.clone());
            let mut writer = OriginalStreamWriter::new();
            vm.write_cpp_object_in_stage(&mut writer, &obj, 1);
            let bytes = writer.into_inner();
            let restored = SceneVm::read_cpp_object(&mut OriginalStreamReader::new(&bytes))
                .expect("restored object");
            assert_eq!(restored.button.group_idx(), Some(3));
            assert_eq!(restored.button.group_element, group_element);
        }
    }

    #[test]
    fn closed_mwnd_does_not_reopen_after_save_load_round_trip() {
        use crate::original_save::{OriginalStreamReader, OriginalStreamWriter};
        let chunk = Box::leak(scene_chunk(&[]).into_boxed_slice());
        let stream = SceneStream::new(chunk).expect("empty scene stream");
        let vm = SceneVm::new(stream, CommandContext::new(PathBuf::from(".")));

        let mut mwnd = runtime::globals::MwndState::default();
        // Simulate a window that was previously loaded as open (window_appear=true)
        // and later closed (open=false).
        mwnd.window_appear = true;
        mwnd.open = false;
        mwnd.name_text = "Hidden speaker".to_string();
        mwnd.name_appear = false;

        let mut writer = OriginalStreamWriter::new();
        vm.write_cpp_mwnd(&mut writer, &mwnd);
        let bytes = writer.into_inner();
        let mut reader = OriginalStreamReader::new(&bytes);
        let restored = SceneVm::read_cpp_mwnd(&mut reader).expect("restored mwnd");
        assert!(!restored.open);
        assert!(!restored.window_appear);
        assert_eq!(restored.name_text, "Hidden speaker");
        assert!(!restored.name_appear);
    }
}

#[allow(dead_code)]
mod fa_prof {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static MAP: RefCell<HashMap<String,(f64,u64)>> = RefCell::new(HashMap::new());
        static TICK: RefCell<u64> = const { RefCell::new(0) };
        static T0: RefCell<Option<std::time::Instant>> = const { RefCell::new(None) };
        static TOT: RefCell<HashMap<String,(f64,u64)>> = RefCell::new(HashMap::new());
    }
    pub fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var_os("SIGLUS_FA_PROF").is_some()
                || crate::perf_flags::is_set("SIGLUS_TICKP")
        })
    }
    pub fn begin() {
        if enabled() {
            T0.with(|t| *t.borrow_mut() = Some(std::time::Instant::now()));
        }
    }
    pub fn add(name: &str, secs: f64) {
        MAP.with(|m| {
            let mut b = m.borrow_mut();
            let e = b.entry(name.to_string()).or_insert((0.0, 0));
            e.0 += secs;
            e.1 += 1;
        });
    }
    pub fn end_tick(scene: &str) {
        if !enabled() && !super::op_prof::enabled() {
            return;
        }
        let n = TICK.with(|t| {
            let mut b = t.borrow_mut();
            *b += 1;
            *b
        });
        let (fa_ms, calls) = MAP.with(|m| {
            let mut b = m.borrow_mut();
            let fa: f64 = b.values().map(|e| e.0).sum();
            let c: u64 = b.values().map(|e| e.1).sum();
            for (k, (s0, c0)) in b.iter() {
                TOT.with(|t| {
                    let mut t = t.borrow_mut();
                    let e = t.entry(k.clone()).or_insert((0.0, 0));
                    e.0 += s0;
                    e.1 += c0;
                });
            }
            if n % 200 == 0 {
                let mut v: Vec<_> = TOT.with(|t| {
                    t.borrow()
                        .iter()
                        .map(|(k, (s0, c0))| (k.clone(), *s0, *c0))
                        .collect()
                });
                v.sort_by(|a, x| x.1.partial_cmp(&a.1).unwrap());
                for (k, s0, c0) in v.iter().take(6) {
                    eprintln!("[FA_TOT] {:<26} {:>10.1}ms {:>7}x", k, s0 * 1000.0, c0);
                }
            }
            b.clear();
            (fa * 1000.0, c)
        });
        let tick_ms = T0.with(|t| {
            t.borrow()
                .map(|t0| t0.elapsed().as_secs_f64() * 1000.0)
                .unwrap_or(0.0)
        });
        if super::op_prof::enabled() && n % 150 == 0 {
            super::op_prof::dump();
        }
        if crate::perf_flags::is_set("SIGLUS_TICKP") {
            eprintln!(
                "[TICKP] n={} scene={} tick={:.1} fa={:.1} rest={:.1} facalls={}",
                n,
                scene,
                tick_ms,
                fa_ms,
                tick_ms - fa_ms,
                calls
            );
        }
    }
}

#[allow(dead_code)]
mod op_prof {
    use std::cell::RefCell;
    use std::time::Instant;
    pub fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("SIGLUS_OP_PROF").is_some())
    }
    thread_local! {
        static T: RefCell<Vec<(f64,u64)>> = RefCell::new(vec![(0.0,0u64); 8]);
    }
    const NAMES: [&str; 8] = [
        "step_inner",
        "exec_property",
        "exec_call_property",
        "exec_call_assign",
        "push_int",
        "push_element",
        "elm_resolve",
        "other",
    ];
    thread_local! { static OPS: RefCell<[u64;256]> = const { RefCell::new([0u64;256]) }; }
    pub fn count_op(op: u8) {
        OPS.with(|c| {
            c.borrow_mut()[op as usize] += 1;
        });
    }
    pub fn mark(i: usize, t0: Instant) {
        T.with(|c| {
            let mut b = c.borrow_mut();
            b[i].0 += t0.elapsed().as_secs_f64();
            b[i].1 += 1;
        });
    }
    pub fn dump() {
        T.with(|c| {
            let b = c.borrow();
            eprintln!("[OP_PROF] ----");
            {
                let mut v: Vec<_> = OPS.with(|c| {
                    c.borrow()
                        .iter()
                        .enumerate()
                        .filter(|(_, n)| **n > 0)
                        .map(|(o, n)| (o, *n))
                        .collect()
                });
                v.sort_by(|a, b| b.1.cmp(&a.1));
                let tot: u64 = v.iter().map(|x| x.1).sum();
                eprintln!(
                    "[OP_PROF] total_ops={} top={:?}",
                    tot,
                    &v[..v.len().min(10)]
                );
            }
            for (i, n) in NAMES.iter().enumerate() {
                if b[i].1 > 0 {
                    eprintln!(
                        "[OP_PROF] {:<20} {:>10.1}ms {:>8}x",
                        n,
                        b[i].0 * 1000.0,
                        b[i].1
                    );
                }
            }
        });
    }
}
