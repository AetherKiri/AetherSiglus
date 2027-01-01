use super::*;
use forms::codes::syscom_op::*;
use input::{VmKey, VmMouseButton};
use siglus_assets::gameexe::GameexeConfig;

fn context(config: &str) -> CommandContext {
    let mut ctx = CommandContext::new(std::env::temp_dir().join("siglus-test-empty"));
    ctx.tables.gameexe = Some(GameexeConfig::from_text(config));
    ctx.apply_gameexe_runtime_defaults();
    ctx
}

fn syscom(ctx: &mut CommandContext, op: i32, arg: i64) -> Value {
    ctx.vm_call = Some(VmCallMeta {
        element: vec![63, op],
        ..Default::default()
    });
    assert!(dispatch_form_code(ctx, 63, &[Value::Int(arg)]).unwrap());
    ctx.vm_call = None;
    ctx.stack.pop().unwrap()
}

#[test]
fn menu_config_and_system_extras_are_independent_of_choices() {
    let mut ctx = context(
        "#SYSTEM.EXTRA_INT_VALUE.CNT=1\n#SYSTEM.EXTRA_INT_VALUE.000=11\n#SYSTEM.EXTRA_STR_VALUE.CNT=2\n#SYSTEM.EXTRA_STR_VALUE.001=Beta\n#SYSCOMMENU.AUTO_SKIP=0,0,Hidden\n#SYSCOMMENU.LOCAL_EXTRA_SWITCH.002=0,1,0,Hidden\n#SYSCOMMENU.LOCAL_EXTRA_MODE.003=0,1,2,Hidden\n",
    );
    ctx.globals.last_selection_message = "choice".into();
    assert_eq!(
        syscom(&mut ctx, GET_SYSTEM_EXTRA_INT_VALUE, 0).as_i64(),
        Some(11)
    );
    assert_eq!(
        syscom(&mut ctx, GET_SYSTEM_EXTRA_STR_VALUE, 1).as_str(),
        Some("Beta")
    );
    assert_eq!(
        syscom(&mut ctx, GET_SYSTEM_EXTRA_STR_VALUE, -1).as_str(),
        Some("")
    );
    assert_eq!(
        syscom(&mut ctx, GET_AUTO_SKIP_EXIST_FLAG, 0).as_i64(),
        Some(0)
    );
    assert_eq!(
        syscom(&mut ctx, GET_LOCAL_EXTRA_SWITCH_EXIST_FLAG, 2).as_i64(),
        Some(0)
    );
    assert_eq!(
        syscom(&mut ctx, GET_LOCAL_EXTRA_MODE_EXIST_FLAG, 3).as_i64(),
        Some(0)
    );
    ctx.globals.script.hide_mwnd_disable = true;
    ctx.refresh_syscom_button_availability();
    ctx.globals.script.msg_back_disable = true;
    for op in [
        CHECK_SAVE_ENABLE,
        CHECK_RETURN_TO_SEL_ENABLE,
        CHECK_HIDE_MWND_ENABLE,
        CHECK_MSG_BACK_ENABLE,
    ] {
        assert_eq!(syscom(&mut ctx, op, 0).as_i64(), Some(0), "{op}");
    }
    assert_eq!(syscom(&mut ctx, CHECK_LOAD_ENABLE, 0).as_i64(), Some(1));
}

#[test]
fn script_history_open_requires_text_but_does_not_require_a_menu_button() {
    let mut ctx = context("");
    syscom(&mut ctx, OPEN_MSG_BACK, 0);
    assert!(!ctx.globals.syscom.msg_back_open);
    assert!(forms::stage::cd_text_current_mwnd(&mut ctx, "Line", 1));
    ctx.globals.syscom.msg_back.exist = false;
    assert_eq!(syscom(&mut ctx, CHECK_MSG_BACK_ENABLE, 0).as_i64(), Some(0));
    syscom(&mut ctx, OPEN_MSG_BACK, 0);
    assert!(ctx.globals.syscom.msg_back_open);
}

#[test]
fn menu_buttons_follow_runtime_availability_and_the_selected_slot() {
    let mut ctx = context(
        "#QUICK_SAVE.CNT=1\n#SYSCOMMENU.LOCAL_EXTRA_SWITCH.002=0,1,0,Hidden\n#SYSCOMMENU.LOCAL_EXTRA_MODE.001=1,1,2,Mode\n",
    );
    let button = |sys_type, sys_type_opt| globals::ObjectButtonState {
        sys_type,
        sys_type_opt,
        ..Default::default()
    };
    let available = |ctx: &CommandContext, kind, index| {
        syscom_feature_enabled_for_button(&ctx.globals.syscom, &button(kind, index))
    };
    for (kind, op) in [
        (TNM_SYSCOM_TYPE_RETURN_SEL, CHECK_RETURN_TO_SEL_ENABLE),
        (TNM_SYSCOM_TYPE_SAVE, CHECK_SAVE_ENABLE),
        (TNM_SYSCOM_TYPE_MSG_BACK, CHECK_MSG_BACK_ENABLE),
    ] {
        assert!(!available(&ctx, kind, 0));
        assert_eq!(syscom(&mut ctx, op, 0).as_i64(), Some(0));
    }
    let mut sel = crate::original_save::OriginalLocalSaveEnvelope::empty_from_slot(
        &globals::SaveSlotState::default(),
    );
    sel.save_id = [1; 7];
    ctx.globals.syscom.sel_save_ids.push(sel.save_id);
    ctx.selection_saves.push(sel);
    ctx.local_save_snapshot = Some(LocalSaveSnapshot {
        local_stream: vec![1],
        ..Default::default()
    });
    ctx.refresh_syscom_button_availability();
    assert!(available(&ctx, TNM_SYSCOM_TYPE_RETURN_SEL, 0));
    assert!(available(&ctx, TNM_SYSCOM_TYPE_SAVE, 0));
    assert!(available(&ctx, TNM_SYSCOM_TYPE_QUICK_SAVE, 0));
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_QUICK_SAVE, 1));
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_QUICK_LOAD, 0));
    ctx.globals.syscom.quick_save_slots = vec![
        globals::SaveSlotState {
            exist: true,
            ..Default::default()
        };
        2
    ];
    assert!(available(&ctx, TNM_SYSCOM_TYPE_QUICK_LOAD, 0));
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_QUICK_LOAD, 1));
    assert!(forms::stage::cd_text_current_mwnd(&mut ctx, "Line", 1));
    ctx.refresh_syscom_button_availability();
    assert!(available(&ctx, TNM_SYSCOM_TYPE_MSG_BACK, 0));
    assert_eq!(syscom(&mut ctx, CHECK_MSG_BACK_ENABLE, 0).as_i64(), Some(1));
    ctx.globals.script.msg_back_disable = true;
    ctx.globals.script.hide_mwnd_disable = true;
    ctx.refresh_syscom_button_availability();
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_MSG_BACK, 0));
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_HIDE_MWND, 0));
    ctx.globals.script.cur_koe_no = -1;
    ctx.refresh_syscom_button_availability();
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_KOE_PLAY, 0));
    ctx.globals.script.cur_koe_no = 0;
    ctx.refresh_syscom_button_availability();
    assert!(available(&ctx, TNM_SYSCOM_TYPE_KOE_PLAY, 0));
    ctx.globals.syscom.config_feature.exist = false;
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_CONFIG, 0));
    assert!(!available(&ctx, TNM_SYSCOM_TYPE_LOCAL_EXTRA_SWITCH, 2));
    assert!(available(&ctx, TNM_SYSCOM_TYPE_LOCAL_EXTRA_MODE, 1));
    assert_eq!(
        syscom_mode_for_button(
            &ctx.globals.syscom,
            &button(TNM_SYSCOM_TYPE_LOCAL_EXTRA_MODE, 1)
        ),
        2
    );
    ctx.globals.syscom.original_config.global_extra_mode_flag[2] = 3;
    assert_eq!(
        syscom_mode_for_button(
            &ctx.globals.syscom,
            &button(TNM_SYSCOM_TYPE_GLOBAL_EXTRA_MODE, 2)
        ),
        3
    );
    for index in [-1, 4] {
        assert_eq!(
            syscom(&mut ctx, GET_LOCAL_EXTRA_MODE_EXIST_FLAG, index).as_i64(),
            Some(0)
        );
        assert!(!available(&ctx, TNM_SYSCOM_TYPE_LOCAL_EXTRA_MODE, index));
    }
}

#[test]
fn object_settings_apply_by_slot_and_in_file_order() {
    let mut ctx = context(
        "#OBJECT.CNT=8\n#OBJECT.001-003.OBJECT_DISP_NO=0\n#OBJECT.002.OBJECT_DISP_NO=-1\n#OBJECT.004.SPACE_HIDE=1\n",
    );
    ctx.globals.syscom.original_config.object_disp_flag[0] = false;
    assert!(!ctx.object_slot_visible(1));
    assert!(ctx.object_slot_visible(2));
    assert!(!ctx.object_slot_visible(3));
    assert!(ctx.object_slot_visible(4));
    ctx.globals.syscom.hide_mwnd.onoff = true;
    assert!(!ctx.object_slot_visible(4));
}

#[test]
fn script_overrides_do_not_replace_player_preferences() {
    let mut ctx = context("");
    syscom(&mut ctx, SET_AUTO_MODE_MOJI_WAIT, 70);
    syscom(&mut ctx, SET_AUTO_MODE_MIN_WAIT, 300);
    ctx.globals.script.auto_mode_moji_wait = 31;
    ctx.globals.script.auto_mode_min_wait = 301;
    let saved = forms::syscom::config_state_for_save(&ctx);
    assert_eq!(
        (saved.auto_mode_moji_wait, saved.auto_mode_min_wait),
        (70, 300)
    );
    assert_eq!(
        syscom(&mut ctx, GET_AUTO_MODE_MOJI_WAIT, 0).as_i64(),
        Some(70)
    );
    ctx.globals.script.auto_mode_moji_wait = -1;
    ctx.globals.script.auto_mode_min_wait = -1;
    ctx.globals.script.auto_mode_moji_cnt = 10;
    ctx.globals.script.auto_mode_flag = true;
    ctx.ui.begin_wait_message();
    for (ms, due) in [(701, false), (1000, false), (1001, true)] {
        ctx.ui.mwnd.msg.wait_started_at =
            Some(crate::platform_time::Instant::now() - std::time::Duration::from_millis(ms));
        assert_eq!(
            ctx.ui
                .auto_advance_due(&ctx.globals.script, &ctx.globals.syscom),
            due
        );
    }
    syscom(&mut ctx, SET_WHEEL_NEXT_MESSAGE_ONOFF, 0);
    assert!(!ctx.should_wheel_advance_message());
    syscom(&mut ctx, SET_KOE_DONT_STOP_ONOFF, 1);
    assert!(!ctx.should_stop_koe_on_advance());
    ctx.globals.script.koe_dont_stop_off_flag = true;
    assert!(ctx.should_stop_koe_on_advance());
    ctx.globals.script.koe_dont_stop_on_flag = true;
    assert!(!ctx.should_stop_koe_on_advance());
    ctx.globals.script.mwnd_anime_off_flag = true;
    assert_eq!(ctx.mwnd_animation_time(400), 0);
    ctx.globals.script.mwnd_anime_on_flag = true;
    assert_eq!(ctx.mwnd_animation_time(400), 400);
}

#[test]
fn ordinary_choices_hit_only_enabled_rows_and_require_a_matching_release() {
    let mut ctx = context("");
    let args = [
        Value::Str("Off".into()),
        Value::Int(0),
        Value::Str("One".into()),
        Value::Str("Read".into()),
        Value::Int(2),
        Value::Int(6),
        Value::Str("Two".into()),
    ];
    assert!(forms::stage::dispatch_current_mwnd_global_op(
        &mut ctx,
        constants::elm_value::GLOBAL_SEL_CANCEL,
        &args
    ));
    ctx.sync_mwnd_window_ui();
    let (form, stage, index) = ctx.globals.focused_stage_mwnd.unwrap();
    let m = &ctx.globals.stage_forms[&form].mwnd_lists[&stage][index];
    let sel = m.selection.as_ref().unwrap();
    assert_eq!(sel.cursor, 1);
    assert_eq!(sel.choices[2].color, 6);
    assert_eq!(sel.choices[3].color, -1);
    let (x, y) = ctx
        .ui
        .pointer_in_mwnd_message((form, stage, index), 0, 0, ctx.screen_w, ctx.screen_h)
        .unwrap();
    let pos = |i: usize| {
        (
            (sel.choices[i].pos.0 as f32 - x) as i32,
            (sel.choices[i].pos.1 as f32 - y) as i32,
        )
    };
    let (one, read, two) = (pos(1), pos(2), pos(3));
    assert!(ctx.ui.mwnd.msg.glyphs.iter().any(|g| g.appeared));
    let parked = std::mem::take(&mut ctx.wait);
    ctx.excall_state.ex_call_flag = true;
    ctx.on_key_down(VmKey::Enter);
    assert!(ctx.focused_mwnd_selection().is_some());
    ctx.excall_state.ex_call_flag = false;
    ctx.wait = parked;
    ctx.on_key_up(VmKey::Enter);
    ctx.on_key_down(VmKey::ArrowDown);
    assert_eq!(
        ctx.globals.stage_forms[&form].mwnd_lists[&stage][index]
            .selection
            .as_ref()
            .unwrap()
            .cursor,
        3
    );
    for (from, to) in [
        ((-90, -90), (-90, -90)),
        (read, read),
        (one, two),
        (two, two),
    ] {
        ctx.on_mouse_move(from.0, from.1);
        ctx.on_mouse_down(VmMouseButton::Left);
        assert!(ctx.wait_poll());
        ctx.on_mouse_move(to.0, to.1);
        ctx.on_mouse_up(VmMouseButton::Left);
        assert_eq!(ctx.wait_poll(), from != two);
    }
    assert_eq!(ctx.stack.pop().and_then(|v| v.as_i64()), Some(3));
    assert_eq!(ctx.globals.last_selection_message, "Two");
    assert!(ctx.globals.stage_forms[&form].mwnd_lists[&stage][index].clear_ready);
}

#[test]
fn gameexe_shortcuts_and_flicks_dispatch_once() {
    let mut ctx = context(
        "#SHORTCUT.CNT=1\n#SHORTCUT.000.KEY=13\n#SHORTCUT.000.COND=1\n#SHORTCUT.000.SCENE=\"menu\",\"open\"\n#FLICK_SCENE.CNT=1\n#FLICK_SCENE.0.ANGLE=6\n#FLICK_SCENE.0.SCENE=\"log\",02\n",
    );
    ctx.input.on_key_down(VmKey::Enter);
    ctx.handle_configured_shortcut(13, 1);
    assert!(ctx.globals.pending_button_actions.is_empty());
    ctx.input.on_key_up(VmKey::Enter);
    ctx.globals.script.shortcut_disable = true;
    ctx.handle_configured_shortcut(13, 1);
    assert!(ctx.globals.pending_button_actions.is_empty());
    ctx.globals.script.shortcut_disable = false;
    ctx.handle_configured_shortcut(13, 1);
    assert!(
        matches!(ctx.globals.pending_button_actions.pop().unwrap().kind,
        globals::PendingButtonActionKind::UserCall{scn_name,cmd_name,..} if scn_name=="menu" && cmd_name=="open")
    );
    ctx.input.on_mouse_move(10, 10);
    ctx.input.on_mouse_down(VmMouseButton::Left);
    ctx.input.on_mouse_move(110, 10);
    ctx.input.on_mouse_up(VmMouseButton::Left);
    ctx.globals.syscom.read_skip.onoff = true;
    ctx.handle_configured_flick();
    assert!(
        matches!(ctx.globals.pending_button_actions.pop().unwrap().kind,
        globals::PendingButtonActionKind::UserCall{scn_name,z_no:2,..} if scn_name=="log")
    );
    assert!(!ctx.globals.syscom.read_skip.onoff);
    ctx.handle_configured_flick();
    assert!(ctx.globals.pending_button_actions.is_empty());
}

#[test]
fn message_recording_and_wait_flags_are_independent() {
    let mut ctx = context("");
    ctx.globals.script.msg_back_off = true;
    assert!(forms::stage::cd_text_current_mwnd(&mut ctx, "Hidden", 1));
    assert!(ctx.msg_back_visible_entry_indices().is_empty());
    ctx.wait.clear();
    ctx.globals.script.ignore_r_flag = true;
    assert!(forms::stage::dispatch_current_mwnd_global_op(
        &mut ctx,
        constants::elm_value::GLOBAL_R,
        &[]
    ));
    assert!(!ctx.wait.waiting_for_key());
    assert!(!ctx.wait.message_reveal_waiting());
}

#[test]
fn voice_delay_starts_after_playback_and_uses_the_player_minimum() {
    use crate::platform_time::{Duration, Instant};
    let mut ctx = context("");
    ctx.globals.script.auto_mode_flag = true;
    ctx.globals.script.auto_mode_min_wait = 0;
    syscom(&mut ctx, SET_AUTO_MODE_MIN_WAIT, 300);
    ctx.ui.begin_wait_message();
    ctx.ui.mwnd.msg.voice_auto_wait = true;
    ctx.ui.mwnd.msg.wait_started_at = Some(Instant::now() - Duration::from_secs(5));
    ctx.ui.update_voice_wait(true);
    assert!(
        !ctx.ui
            .auto_advance_due(&ctx.globals.script, &ctx.globals.syscom)
    );
    ctx.ui.update_voice_wait(false);
    assert!(
        !ctx.ui
            .auto_advance_due(&ctx.globals.script, &ctx.globals.syscom)
    );
    ctx.ui.mwnd.msg.voice_ended_at = Some(Instant::now() - Duration::from_millis(301));
    assert!(
        ctx.ui
            .auto_advance_due(&ctx.globals.script, &ctx.globals.syscom)
    );
}

#[test]
fn system_menu_opens_when_only_a_stale_object_movie_is_current() {
    let mut ctx = CommandContext::new(PathBuf::from("."));
    // OBJECT.CREATE_MOVIE also populates MovieManager::current, and it is
    // not cleared when the object movie finishes. The reference engine's
    // cancel_call_proc() only looks at Gp_sound->m_mov (the global MOV
    // element), so a stale object movie must not disable right-click.
    ctx.movie.set_current_for_test(crate::movie::MovieInfo {
        path: PathBuf::from("dummy.omv"),
        width: None,
        height: None,
        fps: None,
        decoded_frames: None,
        audio_duration_ms: None,
    });
    assert!(ctx.movie.current().is_some());
    assert!(!ctx.globals.mov.playing);

    assert!(ctx.open_syscom_menu_from_cancel_key());
    assert!(matches!(
        ctx.globals.syscom.pending_proc.as_ref().map(|p| p.kind),
        Some(globals::SyscomPendingProcKind::OpenSyscomMenu)
    ));
}

#[test]
fn system_menu_stays_blocked_while_the_global_movie_plays() {
    let mut ctx = CommandContext::new(PathBuf::from("."));
    ctx.globals.mov.playing = true;
    assert!(!ctx.open_syscom_menu_from_cancel_key());
    assert!(ctx.globals.syscom.pending_proc.is_none());
}

#[test]
fn story_config_uses_game_scene_but_solo_and_nested_calls_do_not_reenter_it() {
    use globals::SyscomPendingProcKind::{OpenConfig, OpenConfigDialog};
    for (op, in_excall, kind) in [
        (CALL_CONFIG_MENU, false, OpenConfig),
        (CALL_CONFIG_MENU, true, OpenConfigDialog),
        (CALL_CONFIG_VOLUME_MENU, false, OpenConfigDialog),
        (CALL_CONFIG_SYSTEM_MENU, true, OpenConfigDialog),
    ] {
        let mut ctx = context("#CONFIG_SCENE=\"custom_settings\",04");
        ctx.excall_state.ex_call_flag = in_excall;
        ctx.vm_call = Some(VmCallMeta {
            element: vec![63, op],
            ..Default::default()
        });
        assert!(dispatch_form_code(&mut ctx, 63, &[]).unwrap());
        assert_eq!(ctx.globals.syscom.pending_proc.unwrap().kind, kind);
        assert_eq!(ctx.globals.syscom.last_menu_call, op);
    }
}

#[test]
fn cancel_and_middle_click_do_not_decide_a_waiting_message() {
    for button in [VmMouseButton::Right, VmMouseButton::Middle] {
        let mut ctx = context("");
        ctx.ui.begin_wait_message();
        ctx.wait.wait_key();
        ctx.on_mouse_down(button);
        ctx.on_mouse_up(button);
        assert!(ctx.wait.waiting_for_key());
        assert!(ctx.ui.message_waiting());
        assert_eq!(
            ctx.globals.syscom.pending_proc.is_some(),
            button == VmMouseButton::Right
        );
    }
}

#[test]
fn hidden_message_consumes_the_restore_click_and_restarts_auto_wait() {
    use crate::platform_time::{Duration, Instant};
    for button in [VmMouseButton::Left, VmMouseButton::Right] {
        let mut ctx = context("");
        ctx.ui.begin_wait_message();
        ctx.wait.wait_key();
        ctx.globals.syscom.hide_mwnd.onoff = true;
        let old = Instant::now() - Duration::from_secs(3);
        ctx.ui.mwnd.msg.wait_started_at = Some(old);
        ctx.on_mouse_wheel(-120);
        ctx.on_mouse_down(button);
        assert!(ctx.globals.syscom.hide_mwnd.onoff);
        ctx.on_mouse_up(button);
        assert!(!ctx.globals.syscom.hide_mwnd.onoff);
        assert!(ctx.ui.mwnd.msg.wait_started_at.unwrap() > old);
        assert!(ctx.ui.message_waiting() && ctx.wait.waiting_for_key());
        assert!(ctx.globals.syscom.pending_proc.is_none());
        assert_eq!(ctx.input.take_native_decide_cancel(true), None);
        ctx.on_mouse_down(VmMouseButton::Left);
        ctx.on_mouse_up(VmMouseButton::Left);
        assert!(!ctx.ui.message_waiting());
    }
}

fn voice_history(config: &str) -> (CommandContext, i32, i32) {
    let mut ctx = context(config);
    let mut history = globals::MsgBackState::default();
    history.add_koe(11, 2, 0, 0);
    history.add_koe(12, 3, 0, 0);
    history.add_msg("First row", "", 0, 0);
    history.next();
    history.add_msg("Silent row", "", 0, 1);
    ctx.globals
        .msgbk_forms
        .insert(ctx.ids.form_global_msgbk, history);
    ctx.globals.syscom.msg_back_open = true;
    let p = ctx.build_msg_back_projection().unwrap();
    let row = &p.text_entries[0];
    let x = p.window_x + row.x + 50;
    let y = p.window_y + row.y + row.height as i32 / 2;
    ctx.ui.set_msg_back_projection(Some(p));
    (ctx, x, y)
}

#[test]
fn backlog_taps_cycle_voices_without_replacing_the_current_message() {
    let (mut ctx, x, y) = voice_history("#MSGBK.MSG_CLICK_ACTION=1");
    ctx.globals.syscom.replay_koe = Some((99, 9));
    for (offset, character) in [(1, 2), (-3, 3), (0, 2)] {
        ctx.on_mouse_move(x, y);
        ctx.on_mouse_down(VmMouseButton::Left);
        ctx.on_mouse_move(x + offset, y + offset);
        ctx.build_msg_back_projection().unwrap();
        ctx.on_mouse_up(VmMouseButton::Left);
        assert_eq!(ctx.globals.sound_routing.koe_chara_no, character);
        assert!(ctx.globals.sound_routing.koe_ex_flag);
        assert_eq!(ctx.globals.syscom.replay_koe, Some((99, 9)));
        assert!(ctx.globals.syscom.msg_back_open);
    }
}

#[test]
fn backlog_drag_and_silent_rows_never_replay_the_previous_target() {
    let (mut ctx, x, y) = voice_history("#MSGBK.MSG_CLICK_ACTION=1");
    ctx.on_mouse_move(x, y);
    ctx.on_mouse_down(VmMouseButton::Left);
    ctx.on_mouse_move(x, y + 32);
    assert!(ctx.globals.syscom.msg_back_content_dragging);
    ctx.on_mouse_move(x, y);
    ctx.on_mouse_up(VmMouseButton::Left);
    let p = ctx.build_msg_back_projection().unwrap();
    let y2 = p.window_y + p.text_entries[1].y + 6;
    ctx.on_mouse_move(x, y2);
    ctx.on_mouse_down(VmMouseButton::Left);
    ctx.on_mouse_up(VmMouseButton::Left);
    assert!(!ctx.globals.sound_routing.koe_ex_flag);
    assert_eq!(ctx.msg_back_state().unwrap().history[0].koe_play_no, 0);
}

#[test]
fn backlog_load_and_disabled_rows_have_no_voice_tap_allowance() {
    for action in [0, 2] {
        let (mut ctx, x, y) = voice_history(&format!("#MSGBK.MSG_CLICK_ACTION={action}"));
        ctx.on_mouse_move(x, y);
        ctx.on_mouse_down(VmMouseButton::Left);
        ctx.on_mouse_move(x + 1, y);
        assert!(ctx.globals.syscom.msg_back_content_dragging);
        ctx.on_mouse_up(VmMouseButton::Left);
        assert!(ctx.globals.syscom.pending_proc.is_none());
        assert!(!ctx.globals.sound_routing.koe_ex_flag);
    }
}

#[test]
fn right_click_closes_backlog_without_opening_syscom_menu() {
    let mut ctx = CommandContext::new(std::env::temp_dir().join("siglus-backlog-right-click"));
    ctx.globals.syscom.msg_back_open = true;

    ctx.on_mouse_down(input::VmMouseButton::Right);
    assert!(!ctx.globals.syscom.msg_back_open);
    assert!(ctx.globals.syscom.pending_proc.is_none());

    ctx.on_mouse_up(input::VmMouseButton::Right);
    assert!(
        ctx.globals.syscom.pending_proc.is_none(),
        "the right-up that closes the backlog must not open the syscom menu"
    );

    // A later, independent right click still opens the menu.
    ctx.on_mouse_down(input::VmMouseButton::Right);
    ctx.on_mouse_up(input::VmMouseButton::Right);
    assert!(matches!(
        ctx.globals.syscom.pending_proc,
        Some(globals::SyscomPendingProc {
            kind: globals::SyscomPendingProcKind::OpenSyscomMenu,
            ..
        })
    ));
}

#[test]
fn backlog_load_button_is_projected_only_for_resident_snapshots() {
    let mut ctx = CommandContext::new(std::env::temp_dir().join("siglus-backlog-load-flag"));
    let form = ctx.ids.form_global_msgbk;
    let tid = [2026, 12, 2, 13, 45, 6, 789];
    let mut history = globals::MsgBackState::default();
    history.add_msg("Backlog load", "", 0, 0);
    history.history[0].save_id = tid;
    history.history[0].save_id_check_flag = true;
    ctx.globals.msgbk_forms.insert(form, history);
    ctx.globals.syscom.msg_back_open = true;

    // A new session can read history IDs without owning the snapshots.
    assert!(
        ctx.build_msg_back_projection()
            .unwrap()
            .load_buttons
            .is_empty()
    );

    ctx.backlog_saves.insert(tid, LocalSaveSnapshot::default());
    let projection = ctx.build_msg_back_projection().unwrap();
    assert_eq!(projection.load_buttons.len(), 1);
    assert_eq!(projection.load_buttons[0].history_index, 0);
}

#[test]
fn backlog_buttons_follow_button_action_hit_and_push_patterns() {
    let mut ctx = CommandContext::new(std::env::temp_dir().join("siglus-backlog-button-state"));
    ctx.tables.gameexe = Some(crate::formats::gameexe::GameexeConfig::from_text(
        "#MSGBK_ITEM.KOE_BTN.ACTION=1\n\
             #MSGBK_ITEM.LOAD_BTN.ACTION=1",
    ));
    let mut templates = vec![tables::ButtonActionTemplate::default(); 2];
    templates[1].state[0] = tables::ButtonActionPattern {
        rep_pat_no: 0,
        rep_pos_x: 0,
        rep_pos_y: 0,
        rep_tr: 255,
        rep_bright: 0,
        rep_dark: 0,
    };
    templates[1].state[1] = tables::ButtonActionPattern {
        rep_pat_no: 1,
        rep_pos_x: 0,
        rep_pos_y: 0,
        rep_tr: 255,
        rep_bright: 32,
        rep_dark: 0,
    };
    templates[1].state[2] = tables::ButtonActionPattern {
        rep_pat_no: 2,
        rep_pos_x: 3,
        rep_pos_y: 4,
        rep_tr: 128,
        rep_bright: 10,
        rep_dark: 20,
    };
    ctx.tables.button_action_templates = templates;
    let mut history = globals::MsgBackState::default();
    history.add_koe(10, 2, 0, 0);
    history.add_msg("Backlog button", "", 0, 0);
    ctx.globals
        .msgbk_forms
        .insert(ctx.ids.form_global_msgbk, history);
    ctx.globals.syscom.msg_back_open = true;

    let mut projection = ctx.build_msg_back_projection().unwrap();
    projection.window_x = 100;
    projection.window_y = 50;
    projection.window_w = 320;
    projection.window_h = 200;
    projection.disp_margin = (10, 10, 10, 10);
    projection.koe_buttons = vec![ui::MsgBackEntryButtonProjection {
        history_index: 0,
        file: None,
        x: 30,
        y: 5,
        ..Default::default()
    }];
    ctx.ui.set_msg_back_projection(Some(projection));
    let image = ctx.images.solid_rgba((255, 255, 255, 255));
    ctx.ui.msg_back.koe_buttons = vec![ui::MsgBackButtonRuntime {
        image: Some(image),
        size: Some((20, 20)),
        center: Some((4, 3)),
        ..Default::default()
    }];

    ctx.on_mouse_move(128, 62);
    assert_eq!(
        ctx.ui.msg_back_hit_action(128, 62),
        Some(ui::MsgBackHitAction::ReplayKoe(0))
    );
    let hovered = ctx.build_msg_back_projection().unwrap();
    let visual = hovered.koe_buttons[0].visual;
    assert_eq!(visual.pattern, 1, "BUTTON.ACTION.001.HIT");
    assert_eq!(visual.tr, 255);

    ctx.on_mouse_down(input::VmMouseButton::Left);
    let pushed = ctx.build_msg_back_projection().unwrap();
    let visual = pushed.koe_buttons[0].visual;
    assert_eq!(visual.pattern, 2, "BUTTON.ACTION.001.PUSH");
    assert_eq!((visual.dx, visual.dy), (3, 4));
    assert_eq!(visual.tr, 128);
    assert_eq!(visual.bright, 10);
    assert_eq!(visual.dark, 20);
}

#[test]
fn selected_state_standalone_button_ignores_decided_action_and_captures_click() {
    let mut ctx = CommandContext::new(PathBuf::from("."));
    let form = ctx.ids.form_global_stage;
    let layer_id = ctx.layers.create_layer();
    let image_id = ctx.images.solid_rgba((255, 255, 255, 255));
    let sprite_id = ctx.layers.layer_mut(layer_id).unwrap().create_sprite();
    let sprite = ctx
        .layers
        .layer_mut(layer_id)
        .unwrap()
        .sprite_mut(sprite_id)
        .unwrap();
    sprite.image_id = Some(image_id);
    sprite.visible = true;
    sprite.x = 40;
    sprite.y = 40;
    sprite.size_mode = SpriteSizeMode::Explicit {
        width: 120,
        height: 40,
    };

    let mut btn = globals::ObjectState::default();
    btn.init_param_like();
    btn.used = true;
    btn.object_type = 1;
    btn.backend = globals::ObjectBackend::Rect {
        layer_id,
        sprite_id,
        width: 120,
        height: 40,
    };
    btn.rect_param.left = 40;
    btn.rect_param.top = 40;
    btn.rect_param.right = 160;
    btn.rect_param.bottom = 80;
    btn.set_int_prop(&ctx.ids, ctx.ids.obj_disp, 1);
    btn.set_int_prop(&ctx.ids, ctx.ids.obj_x, 40);
    btn.set_int_prop(&ctx.ids, ctx.ids.obj_y, 40);
    btn.button.enabled = true;
    btn.button.button_no = 1;
    btn.button.group_no = -1;
    btn.button.action_no = 1;
    btn.button.state = TNM_BTN_STATE_SELECT;
    btn.button.decided_action_scn_name = "test_scn".to_string();
    btn.button.decided_action_cmd_name = "test_cmd".to_string();

    ctx.globals
        .stage_forms
        .entry(form)
        .or_default()
        .object_lists
        .insert(1, vec![btn]);

    ctx.on_mouse_move(60, 50);
    ctx.on_mouse_down(input::VmMouseButton::Left);
    assert!(ctx.selected_button_hovered);
    ctx.on_mouse_up(input::VmMouseButton::Left);
    assert!(ctx.globals.pending_button_actions.is_empty());

    // Switching back to NORMAL restores decided action execution.
    ctx.globals
        .stage_forms
        .get_mut(&form)
        .unwrap()
        .object_lists
        .get_mut(&1)
        .unwrap()[0]
        .button
        .state = TNM_BTN_STATE_NORMAL;
    ctx.on_mouse_move(60, 50);
    ctx.on_mouse_down(input::VmMouseButton::Left);
    ctx.on_mouse_up(input::VmMouseButton::Left);
    assert_eq!(ctx.globals.pending_button_actions.len(), 1);
}

#[test]
fn backlog_load_button_keeps_history_open_until_confirmation() {
    let mut ctx = CommandContext::new(std::env::temp_dir().join("siglus-backlog-load-click"));
    let form = ctx.ids.form_global_msgbk;
    let tid = [2026, 12, 2, 13, 45, 6, 790];
    let mut history = globals::MsgBackState::default();
    history.add_msg("Backlog load", "", 0, 0);
    history.history[0].save_id = tid;
    history.history[0].save_id_check_flag = true;
    ctx.backlog_saves.insert(tid, LocalSaveSnapshot::default());
    ctx.globals.msgbk_forms.insert(form, history);
    ctx.globals.syscom.msg_back_open = true;

    let mut projection = ctx.build_msg_back_projection().unwrap();
    projection.window_x = 100;
    projection.window_y = 50;
    projection.window_w = 320;
    projection.window_h = 200;
    projection.disp_margin = (10, 10, 10, 10);
    projection.load_buttons = vec![ui::MsgBackEntryButtonProjection {
        history_index: 0,
        file: None,
        x: 30,
        y: 5,
        ..Default::default()
    }];
    ctx.ui.set_msg_back_projection(Some(projection));
    let image = ctx.images.solid_rgba((255, 255, 255, 255));
    ctx.ui.msg_back.load_buttons = vec![ui::MsgBackButtonRuntime {
        image: Some(image),
        size: Some((20, 20)),
        center: Some((4, 3)),
        ..Default::default()
    }];

    assert_eq!(
        ctx.ui.msg_back_hit_action(128, 62),
        Some(ui::MsgBackHitAction::Load(0))
    );
    ctx.on_mouse_move(128, 62);
    ctx.on_mouse_down(input::VmMouseButton::Left);
    ctx.on_mouse_move(0, 0);
    ctx.on_mouse_up(input::VmMouseButton::Left);
    assert!(ctx.globals.syscom.pending_proc.is_none());

    ctx.on_mouse_move(128, 62);
    ctx.on_mouse_down(input::VmMouseButton::Left);
    assert!(ctx.globals.syscom.pending_proc.is_none());
    ctx.on_mouse_up(input::VmMouseButton::Left);
    assert!(ctx.globals.syscom.msg_back_open);
    let proc = ctx.globals.syscom.pending_proc.as_ref().unwrap();
    assert_eq!(proc.kind, globals::SyscomPendingProcKind::BacklogLoad);
    assert!(proc.warning);
    assert_eq!(proc.save_tid, Some(tid));
    assert_eq!(ctx.globals.syscom.msg_back_load_tid, [0; 7]);
}
