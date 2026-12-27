use anyhow::Result;

use crate::runtime::forms::prop_access;
use crate::runtime::{CommandContext, Value};

pub fn dispatch(ctx: &mut CommandContext, form_id: u32, args: &[Value]) -> Result<bool> {
    let parsed = prop_access::parse_element_chain_ctx(ctx, form_id, args);
    let (chain_pos, chain) = match parsed {
        Some((pos, ch)) if ch.len() >= 2 => (Some(pos), Some(ch)),
        _ => (None, None),
    };

    if let Some(chain) = chain {
        let op = chain[1];
        let params = if let Some(pos) = chain_pos {
            prop_access::script_args(args, pos)
        } else {
            &[]
        };
        // Aether is an offline emulator, not the game's Steamworks client.
        // Accept the native void commands without claiming account sync or
        // loading a game's SDK. In particular RESET must never affect Steam.
        if op == ctx.ids.steam_set_achievement {
            let _name = params.first().and_then(Value::as_str);
        } else if op == ctx.ids.steam_reset_all_status {
            // Keep Steam reset as a no-op in offline Aether builds.
        } else {
            prop_access::store_or_push_prop(ctx, form_id, op, chain_pos.unwrap(), args);
            return Ok(true);
        }
        // Both native commands are void. Only a caller expecting a value
        // needs the compatibility result.
        if prop_access::current_vm_meta(ctx).1 != Some(prop_access::FM_VOID) {
            ctx.push(Value::Int(0));
        }
        return Ok(true);
    }

    prop_access::dispatch_stateful_form(ctx, form_id, args);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use crate::formats::gameexe::GameexeConfig;
    use crate::runtime::{CommandContext, Value, VmCallMeta, achievement::EVENTS, forms::global};

    #[test]
    fn achievement_op_zero_dispatches_without_leaving_a_return_value() {
        let mut ctx = CommandContext::new(std::env::temp_dir());
        ctx.tables.gameexe = Some(GameexeConfig::from_text("#GAMENAME=\"Test Game\""));
        let form = ctx.ids.form_global_steam;
        assert_eq!(form, 166);
        let mut call = |op, args: &[Value]| {
            ctx.vm_call = Some(VmCallMeta {
                element: vec![166, op],
                ..Default::default()
            });
            assert!(global::dispatch_global_form(&mut ctx, form, args).unwrap());
            assert!(ctx.pop().is_none());
        };
        call(0, &[]);
        call(0, &[Value::Str(" ".into())]);
        call(0, &[Value::Str("chapter_1 🏆".into())]);
        call(1, &[]);
        EVENTS.with(|events| {
            // Aether intentionally runs Steam commands offline without emitting
            // achievement notifications or mutating Steam state.
            assert!(events.take().is_empty());
        });
        assert!(!ctx.globals.int_props.contains_key(&form));
        assert!(!ctx.globals.str_props.contains_key(&form));
    }
}
