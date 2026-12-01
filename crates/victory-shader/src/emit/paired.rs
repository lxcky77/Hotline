use super::*;

pub(in super::super) fn accesses_lds(inst: &Inst) -> bool {
    let name = inst.name();
    matches!(inst.fields, Fields::Ds { .. })
        && !name.starts_with("ds_swizzle")
        && !name.contains("permute")
}

pub(in super::super) fn supports_paired_lds(name: &str) -> bool {
    matches!(name, "ds_read_b32" | "ds_write_b32" | "ds_read2_b32" | "ds_write2_b32") || paired_rmw(name).is_some()
}

/// Extended LDS operations supported by paired Wave64 under the opt-in switches
/// (`VICTORY_WAVE_PAIRS_LDS_RTN`, `VICTORY_WAVE_PAIRS_MULTI`, `VICTORY_WAVE_PAIRS_MULTI_CAS`).
pub(in super::super) fn supports_paired_lds_ext(name: &str) -> bool {
    supports_paired_lds(name)
        || matches!(name, "ds_read2st64_b32" | "ds_write2st64_b32" | "ds_cmpst_rtn_b32")
        || paired_rmw_rtn(name).is_some()
}

/// The LDS atomics without a returned value the paired form takes: each lane's is a host
/// atomic of its own, and these integer operations give the same dword in any order
/// (`ds_add_u32`: the depth scan's counters, CS_ScanMip0..3).
fn paired_rmw(name: &str) -> Option<Rmw> {
    Some(match name {
        "ds_min_u32" => Rmw::UMin,
        "ds_max_u32" => Rmw::UMax,
        "ds_min_i32" => Rmw::Min,
        "ds_max_i32" => Rmw::Max,
        "ds_add_u32" => Rmw::Add,
        "ds_sub_u32" => Rmw::Sub,
        "ds_and_b32" => Rmw::And,
        "ds_or_b32" => Rmw::Or,
        "ds_xor_b32" => Rmw::Xor,
        _ => return None,
    })
}

/// Returning integer LDS atomics supported under the opt-in paired Wave64 switches.
fn paired_rmw_rtn(name: &str) -> Option<Rmw> {
    Some(match name {
        "ds_min_rtn_u32" => Rmw::UMin,
        "ds_max_rtn_u32" => Rmw::UMax,
        "ds_min_rtn_i32" => Rmw::Min,
        "ds_max_rtn_i32" => Rmw::Max,
        "ds_add_rtn_u32" => Rmw::Add,
        "ds_sub_rtn_u32" => Rmw::Sub,
        "ds_and_rtn_b32" => Rmw::And,
        "ds_or_rtn_b32" => Rmw::Or,
        "ds_xor_rtn_b32" => Rmw::Xor,
        "ds_wrxchg_rtn_b32" => Rmw::Xchg,
        _ => return None,
    })
}

/// Static convergence verifier for multi-wave (`threads > 64`) paired Wave64:
/// proves every `s_barrier` block post-dominates entry `0`, lies outside every CFG cycle
/// (so every wave hits the exact same barriers strictly once in the same total order),
/// and no loop before any `s_barrier` can cut out via `abort_block` (`Term::Ret`).
/// Returns the map of verified safe back-edge trampoline blocks `latch -> (pred, header)`
/// whose iteration limit is hoisted onto `pred`'s branch edge.
pub(in super::super) fn converged_multi_wave_paired(
    p: &Program,
    st: &Structured,
) -> Result<HashMap<usize, (usize, usize)>, Why> {
    converged_multi_wave_impl(p, st, None)
}

/// Generalization of [`converged_multi_wave_paired`] gated by
/// `VICTORY_WAVE_PAIRS_UNIFORM_BARRIERS=1`: also allows `s_barrier` inside conditional
/// branches or loops when every branch controlling any `s_barrier` (`barrier_ctrl`) is
/// statically proven group-uniform across all waves in the threadgroup (optimistic-GFP
/// over an allowlist of pure ALU/CMP/phi ops and race-free constant-address `ds_read_b32`).
pub(in super::super) fn converged_multi_wave_uniform_barriers(
    p: &Program,
    st: &Structured,
    lds_bytes: u32,
) -> Result<HashMap<usize, (usize, usize)>, Why> {
    converged_multi_wave_impl(p, st, Some(lds_bytes))
}

fn converged_multi_wave_impl(
    p: &Program,
    st: &Structured,
    uniform_barriers_lds: Option<u32>,
) -> Result<HashMap<usize, (usize, usize)>, Why> {
    let n = p.blocks.len();
    if n == 0 {
        return Ok(HashMap::new());
    }
    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut rpo = vec![usize::MAX; n];
    for (idx, &b) in order.iter().enumerate() {
        rpo[b] = idx;
    }
    let idom = crate::ir::idoms(&p.blocks, &order, &rpo);
    let dominates = |a: usize, b: usize| -> bool {
        let mut cur = b;
        loop {
            if cur == a {
                return true;
            }
            let d = idom[cur];
            if d == cur || d == usize::MAX {
                return false;
            }
            cur = d;
        }
    };
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut rpreds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut ends = Vec::new();
    let mut barriers = Vec::new();
    for &b in &order {
        if p.blocks[b].insts.iter().any(|i| i.name() == "s_barrier") {
            barriers.push(b);
        }
        match st.exits[b] {
            LaneExit::Jump(t) => {
                if rpo[t] == usize::MAX {
                    return Err("multi-wave paired CFG reaches an unindexed block");
                }
                succs[b].push(t);
                rpreds[t].push(b);
            }
            LaneExit::Branch { taken, not_taken, .. } => {
                if rpo[taken] == usize::MAX || rpo[not_taken] == usize::MAX {
                    return Err("multi-wave paired CFG reaches an unindexed block");
                }
                succs[b].push(taken);
                rpreds[taken].push(b);
                if not_taken != taken {
                    succs[b].push(not_taken);
                    rpreds[not_taken].push(b);
                }
            }
            LaneExit::End => ends.push(b),
            LaneExit::Indirect => {
                return Err("multi-wave paired Wave64 does not allow indirect jumps");
            }
        }
    }
    // Every reachable block must have a path to an exit (no dead-end infinite loops).
    if !barriers.is_empty() {
        let mut can_end = vec![false; n];
        let mut q = std::collections::VecDeque::new();
        for &e in &ends {
            can_end[e] = true;
            q.push_back(e);
        }
        while let Some(u) = q.pop_front() {
            for &pred in &rpreds[u] {
                if !can_end[pred] {
                    can_end[pred] = true;
                    q.push_back(pred);
                }
            }
        }
        if order.iter().any(|&b| !can_end[b]) {
            return Err("multi-wave paired CFG has a loop without an exit before a barrier");
        }
        // Iterative post-dominators over reachable blocks plus virtual EXIT node `n`.
        let exit = n;
        let mut all = vec![false; n + 1];
        for &b in &order {
            all[b] = true;
        }
        all[exit] = true;
        let mut postdom: Vec<Vec<bool>> = vec![Vec::new(); n + 1];
        let mut exit_set = vec![false; n + 1];
        exit_set[exit] = true;
        postdom[exit] = exit_set;
        for &b in &order {
            postdom[b] = all.clone();
        }
        let mut changed = true;
        while changed {
            changed = false;
            for &b in order.iter().rev() {
                let mut next = vec![true; n + 1];
                if matches!(st.exits[b], LaneExit::End) {
                    next.copy_from_slice(&postdom[exit]);
                } else {
                    for &s in &succs[b] {
                        for i in 0..=n {
                            next[i] &= postdom[s][i];
                        }
                    }
                }
                next[b] = true;
                if next != postdom[b] {
                    postdom[b] = next;
                    changed = true;
                }
            }
        }
        let mut strict_ok = true;
        for &bar in &barriers {
            if !postdom[0][bar] {
                if uniform_barriers_lds.is_none() {
                    return Err("multi-wave paired s_barrier does not post-dominate entry");
                }
                strict_ok = false;
                break;
            }
            let mut seen = vec![false; n];
            let mut stack: Vec<usize> = succs[bar].clone();
            while let Some(u) = stack.pop() {
                if u == bar {
                    if uniform_barriers_lds.is_none() {
                        return Err("multi-wave paired s_barrier lies inside a loop");
                    }
                    strict_ok = false;
                    break;
                }
                if !seen[u] {
                    seen[u] = true;
                    stack.extend_from_slice(&succs[u]);
                }
            }
            if !strict_ok {
                break;
            }
        }
        if !strict_ok {
            let lds_bytes = uniform_barriers_lds.expect("uniform barriers enabled");
            verify_group_uniform_barriers(
                p,
                st,
                &order,
                &rpo,
                &dominates,
                &succs,
                &rpreds,
                &barriers,
                &postdom,
                lds_bytes,
            )?;
        }
    }
    // Loop headers (exact same criterion as Lower::run).
    let mut headers = HashSet::new();
    for &b in &order {
        if p.blocks[b]
            .preds
            .iter()
            .any(|&q| rpo[q] != usize::MAX && rpo[b] <= rpo[q])
        {
            headers.insert(b);
        }
    }
    let is_direct_back = |from: usize, to: usize| headers.contains(&to) && rpo[to] <= rpo[from];
    // Identify safe single-predecessor Jump(header) back-edge trampolines so hitting
    // LOOP_LIMIT exits cleanly through the predecessor branch instead of abort_block (Ret).
    let mut safe_trampolines: HashMap<usize, (usize, usize)> = HashMap::new();
    let mut pred_used: HashSet<usize> = HashSet::new();
    let mut unsafe_jump_backs = Vec::new();
    for &b in &order {
        let LaneExit::Jump(header) = st.exits[b] else {
            continue;
        };
        if !is_direct_back(b, header) {
            continue;
        }
        let cfg_preds: Vec<usize> = p.blocks[b]
            .preds
            .iter()
            .copied()
            .filter(|&q| rpo[q] != usize::MAX)
            .collect();
        let ok = b != 0
            && !headers.contains(&b)
            && !barriers.contains(&b)
            && cfg_preds.len() == 1
            && rpreds[b].len() == 1
            && cfg_preds[0] == rpreds[b][0];
        if ok {
            let pred = cfg_preds[0];
            if let LaneExit::Branch { taken, not_taken, .. } = st.exits[pred] {
                let other = if taken == b && not_taken != b {
                    Some(not_taken)
                } else if not_taken == b && taken != b {
                    Some(taken)
                } else {
                    None
                };
                if let Some(other) = other
                    && !is_direct_back(pred, other)
                    && dominates(header, pred)
                    && !pred_used.contains(&pred)
                {
                    pred_used.insert(pred);
                    safe_trampolines.insert(b, (pred, header));
                    continue;
                }
            }
        }
        unsafe_jump_backs.push(b);
    }
    // Also reject if any safe trampoline's `other` arm is itself another trampoline
    // (hitting the limit on one would enter the other instead of exiting the loop).
    let bad_paired_tramp: Vec<usize> = safe_trampolines
        .iter()
        .filter_map(|(&latch, &(pred, _))| {
            let LaneExit::Branch { taken, not_taken, .. } = st.exits[pred] else {
                return Some(latch);
            };
            let other = if taken == latch { not_taken } else { taken };
            safe_trampolines.contains_key(&other).then_some(latch)
        })
        .collect();
    for latch in bad_paired_tramp {
        safe_trampolines.remove(&latch);
        unsafe_jump_backs.push(latch);
    }
    // No unsafe Jump back-edge (which emits abort_block -> Term::Ret) may precede a barrier.
    if !barriers.is_empty() {
        let mut can_reach_barrier = vec![false; n];
        let mut q = std::collections::VecDeque::new();
        for &bar in &barriers {
            can_reach_barrier[bar] = true;
            q.push_back(bar);
        }
        while let Some(u) = q.pop_front() {
            for &pred in &rpreds[u] {
                if !can_reach_barrier[pred] {
                    can_reach_barrier[pred] = true;
                    q.push_back(pred);
                }
            }
        }
        if unsafe_jump_backs.iter().any(|&b| can_reach_barrier[b]) {
            return Err("multi-wave paired loop limit could abort before an s_barrier");
        }
    }
    Ok(safe_trampolines)
}

#[allow(clippy::too_many_arguments)]
fn verify_group_uniform_barriers(
    p: &Program,
    st: &Structured,
    order: &[usize],
    rpo: &[usize],
    dominates: &dyn Fn(usize, usize) -> bool,
    succs: &[Vec<usize>],
    rpreds: &[Vec<usize>],
    barriers: &[usize],
    postdom: &[Vec<bool>],
    lds_bytes: u32,
) -> Result<(), Why> {
    let n = p.blocks.len();
    let exit = n;
    let pdom_size: Vec<usize> = (0..=n)
        .map(|b| postdom[b].iter().filter(|&&x| x).count())
        .collect();
    let mut ipdom = vec![exit; n];
    for &b in order {
        let mut best = None;
        for d in 0..=n {
            if d != b && postdom[b][d] {
                if best.is_none_or(|cur| pdom_size[d] > pdom_size[cur]) {
                    best = Some(d);
                }
            }
        }
        ipdom[b] = best.ok_or("multi-wave paired CFG missing immediate post-dominator")?;
    }
    let bar_set: HashSet<usize> = barriers.iter().copied().collect();
    // For each branch block `br`, compute its control region: all blocks reachable from
    // `succs[br]` without passing through `ipdom[br]`.
    let mut regions: HashMap<usize, HashSet<usize>> = HashMap::new();
    let mut barrier_ctrl: HashSet<usize> = HashSet::new();
    for &br in order {
        if !matches!(st.exits[br], LaneExit::Branch { .. }) {
            continue;
        }
        let stop = ipdom[br];
        let mut reg = HashSet::new();
        let mut stack: Vec<usize> = succs[br].iter().copied().filter(|&s| s != stop && s != exit).collect();
        while let Some(u) = stack.pop() {
            if reg.insert(u) {
                for &s in &succs[u] {
                    if s != stop && s != exit && !reg.contains(&s) {
                        stack.push(s);
                    }
                }
            }
        }
        if reg.iter().any(|b| bar_set.contains(b)) {
            barrier_ctrl.insert(br);
        }
        regions.insert(br, reg);
    }
    if barrier_ctrl.is_empty() {
        return Ok(());
    }
    // Map every block `b` to the branches `br` that can determine which predecessor enters `b`.
    let mut phi_ctrl: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &b in order {
        if p.blocks[b].phis.is_empty() {
            continue;
        }
        let mut ctrls = Vec::new();
        for (&br, reg) in &regions {
            if rpreds[b].iter().any(|&pred| pred == br || reg.contains(&pred)) {
                ctrls.push(br);
            }
        }
        phi_ctrl[b] = ctrls;
    }
    let full_exec = |b: usize, i: usize, inst: &Inst| -> bool {
        st.guards[b][i].is_none()
            && inst
                .read(Reg::S(EXEC))
                .is_none_or(|e| st.masks.get(&e) == Some(&Bool::TRUE))
    };
    let exec_mask = |inst: &Inst| -> Option<Bool> {
        match inst.read(Reg::S(EXEC)) {
            None => Some(Bool::TRUE),
            Some(e) => st.masks.get(&e).copied(),
        }
    };
    let operand_const = |op: &Operand, inst: &Inst, consts: &HashMap<Value, (u32, Bool)>| -> Option<u32> {
        let use_m = exec_mask(inst)?;
        let ok = |&(k, def_m): &(u32, Bool)| (def_m == Bool::TRUE || def_m == use_m).then_some(k);
        match *op {
            Operand::Const(c) => crate::resource::inline(c),
            Operand::Literal(k) => Some(k),
            Operand::Vector { reg, dwords: 1 } => {
                inst.read(Reg::V(reg)).and_then(|v| consts.get(&v).and_then(ok))
            }
            Operand::Scalar { code, dwords: 1 } => {
                inst.read(Reg::S(code)).and_then(|v| consts.get(&v).and_then(ok))
            }
            _ => None,
        }
    };
    // Track simple compile-time u32 constants (with the EXEC mask under which they hold)
    // for proving constant LDS addresses.
    let mut const_u32: HashMap<Value, (u32, Bool)> = HashMap::new();
    for &b in order {
        for inst in &p.blocks[b].insts {
            let name = inst.name();
            let Some(def_m) = exec_mask(inst) else {
                continue;
            };
            let val = match &inst.fields {
                Fields::Valu(f)
                    if f.abs == 0
                        && f.neg == 0
                        && !f.clamp
                        && f.omod == 0
                        && f.opsel == 0
                        && f.sdwa.is_none()
                        && f.dpp.is_none() =>
                {
                    match name {
                        "v_mov_b32" => f.src.first().and_then(|o| operand_const(o, inst, &const_u32)),
                        "v_add_nc_u32" => {
                            let a = f.src.first().and_then(|o| operand_const(o, inst, &const_u32));
                            let b = f.src.get(1).and_then(|o| operand_const(o, inst, &const_u32));
                            a.zip(b).map(|(x, y)| x.wrapping_add(y))
                        }
                        _ => None,
                    }
                }
                Fields::Sop { src, imm, .. } => match name {
                    "s_mov_b32" => src.first().and_then(|o| operand_const(o, inst, &const_u32)),
                    "s_movk_i32" => imm.map(|k| (k as i16 as i32) as u32),
                    "s_add_u32" | "s_add_i32" => {
                        let a = src.first().and_then(|o| operand_const(o, inst, &const_u32));
                        let b = src.get(1).and_then(|o| operand_const(o, inst, &const_u32));
                        a.zip(b).map(|(x, y)| x.wrapping_add(y))
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(k) = val
                && let Some(&(_, w)) = inst.writes.first()
            {
                let m = if matches!(inst.fields, Fields::Sop { .. }) {
                    Bool::TRUE
                } else {
                    def_m
                };
                const_u32.insert(w, (k, m));
            }
        }
    }
    let ds_const_addrs = |inst: &Inst| -> Option<Vec<u32>> {
        let Fields::Ds { addr: Some(addr), offset0, offset1, .. } = &inst.fields else {
            return None;
        };
        let base = operand_const(addr, inst, &const_u32)?;
        let name = inst.name();
        if matches!(name, "ds_read_b32" | "ds_write_b32") {
            let off = u32::from(*offset0) | (u32::from(*offset1) << 8);
            Some(vec![base.wrapping_add(off)])
        } else if matches!(name, "ds_read2_b32" | "ds_write2_b32") {
            Some(vec![
                base.wrapping_add(u32::from(*offset0) * 4),
                base.wrapping_add(u32::from(*offset1) * 4),
            ])
        } else if matches!(name, "ds_read2st64_b32" | "ds_write2st64_b32") {
            Some(vec![
                base.wrapping_add(u32::from(*offset0) * 256),
                base.wrapping_add(u32::from(*offset1) * 256),
            ])
        } else {
            None
        }
    };
    let lds_read_group_uniform = |b: usize, i: usize, inst: &Inst| -> bool {
        if inst.name() != "ds_read_b32" || !full_exec(b, i, inst) {
            return false;
        }
        let Some(addrs) = ds_const_addrs(inst) else {
            return false;
        };
        let [addr] = addrs.as_slice() else {
            return false;
        };
        let addr = *addr;
        if addr % 4 != 0 || addr.saturating_add(4) > lds_bytes {
            return false;
        }
        // Require a dominating barrier so prior group writes are published to all waves.
        let has_dom_bar = p.blocks[b].insts[..i].iter().any(|x| x.name() == "s_barrier")
            || barriers.iter().any(|&bar| bar != b && dominates(bar, b));
        if !has_dom_bar {
            return false;
        }
        // Check backward to previous s_barrier(s): no unknown or aliasing LDS write allowed.
        let mut bar_before_in_b = false;
        for j in (0..i).rev() {
            let prev = &p.blocks[b].insts[j];
            if prev.name() == "s_barrier" {
                bar_before_in_b = true;
                break;
            }
            if accesses_lds(prev) && !prev.name().starts_with("ds_read") {
                match ds_const_addrs(prev) {
                    Some(waddrs) if !waddrs.contains(&addr) => {}
                    _ => return false,
                }
            }
        }
        if !bar_before_in_b {
            let mut seen = vec![false; n];
            let mut stack: Vec<usize> = rpreds[b].clone();
            while let Some(u) = stack.pop() {
                if seen[u] {
                    continue;
                }
                seen[u] = true;
                let mut hit_bar = false;
                for prev in p.blocks[u].insts.iter().rev() {
                    if prev.name() == "s_barrier" {
                        hit_bar = true;
                        break;
                    }
                    if accesses_lds(prev) && !prev.name().starts_with("ds_read") {
                        match ds_const_addrs(prev) {
                            Some(waddrs) if !waddrs.contains(&addr) => {}
                            _ => return false,
                        }
                    }
                }
                if !hit_bar {
                    stack.extend_from_slice(&rpreds[u]);
                }
            }
        }
        // Also reject any constant-address aliasing LDS write before the next s_barrier.
        let mut bar_after_in_b = false;
        for next in &p.blocks[b].insts[i + 1..] {
            if next.name() == "s_barrier" {
                bar_after_in_b = true;
                break;
            }
            if accesses_lds(next) && !next.name().starts_with("ds_read") {
                if let Some(waddrs) = ds_const_addrs(next)
                    && waddrs.contains(&addr)
                {
                    return false;
                }
            }
        }
        if !bar_after_in_b {
            let mut seen = vec![false; n];
            let mut stack: Vec<usize> = succs[b].clone();
            while let Some(u) = stack.pop() {
                if seen[u] {
                    continue;
                }
                seen[u] = true;
                let mut hit_bar = false;
                for next in &p.blocks[u].insts {
                    if next.name() == "s_barrier" {
                        hit_bar = true;
                        break;
                    }
                    if accesses_lds(next) && !next.name().starts_with("ds_read") {
                        if let Some(waddrs) = ds_const_addrs(next)
                            && waddrs.contains(&addr)
                        {
                            return false;
                        }
                    }
                }
                if !hit_bar {
                    stack.extend_from_slice(&succs[u]);
                }
            }
        }
        true
    };
    let is_pure_uniform_op = |b: usize, i: usize, inst: &Inst| -> bool {
        let name = inst.name();
        match &inst.fields {
            Fields::Sop { .. } => {
                matches!(
                    name,
                    "s_mov_b32"
                        | "s_movk_i32"
                        | "s_add_i32"
                        | "s_add_u32"
                        | "s_sub_i32"
                        | "s_sub_u32"
                        | "s_mul_i32"
                        | "s_lshl_b32"
                        | "s_lshr_b32"
                        | "s_ashr_i32"
                        | "s_and_b32"
                        | "s_or_b32"
                        | "s_xor_b32"
                        | "s_not_b32"
                        | "s_min_i32"
                        | "s_min_u32"
                        | "s_max_i32"
                        | "s_max_u32"
                        | "s_cselect_b32"
                        | "s_ff1_i32_b32"
                        | "s_flbit_i32_b32"
                ) || name.starts_with("s_cmp_")
            }
            Fields::Valu(f) => {
                full_exec(b, i, inst)
                    && f.dpp.is_none()
                    && f.sdwa.is_none()
                    && f.opsel == 0
                    && (matches!(
                        name,
                        "v_mov_b32"
                            | "v_add_nc_u32"
                            | "v_sub_nc_u32"
                            | "v_subrev_nc_u32"
                            | "v_and_b32"
                            | "v_or_b32"
                            | "v_xor_b32"
                            | "v_lshlrev_b32"
                            | "v_lshrrev_b32"
                            | "v_ashrrev_i32"
                            | "v_min_u32"
                            | "v_max_u32"
                            | "v_min_i32"
                            | "v_max_i32"
                            | "v_ffbh_u32"
                            | "v_ffbl_b32"
                            | "v_cndmask_b32"
                            | "v_readfirstlane_b32"
                    ) || (name.starts_with("v_cmp_") && !name.starts_with("v_cmpx_")))
            }
            _ => false,
        }
    };
    let inst_inputs_uniform = |inst: &Inst, uniform: &HashSet<Value>| -> bool {
        let skip_old_dst = if let Fields::Valu(f) = &inst.fields {
            match f.dst {
                Some(Operand::Vector { reg, dwords: 1 }) => {
                    let named = f.src.iter().any(|o| {
                        matches!(*o, Operand::Vector { reg: r, dwords }
                            if (u16::from(r)..u16::from(r) + u16::from(dwords)).contains(&u16::from(reg)))
                    });
                    (!named).then_some(Reg::V(reg))
                }
                _ => None,
            }
        } else {
            None
        };
        inst.reads.iter().all(|&(reg, val)| {
            if matches!(reg, Reg::S(r) if r == EXEC || r == EXEC + 1 || r == NULL) {
                return true;
            }
            if skip_old_dst == Some(reg) {
                return true;
            }
            uniform.contains(&val)
        })
    };
    // Optimistic GFP over the strict allowlist: initialize candidate values as uniform,
    // then prune until fixed point whenever any input or controlling branch is non-uniform.
    let mut uniform: HashSet<Value> = HashSet::new();
    let mut safe_lds_reads: HashSet<(usize, usize)> = HashSet::new();
    for &b in order {
        for ph in &p.blocks[b].phis {
            if !matches!(ph.reg, Reg::S(r) if r == EXEC || r == EXEC + 1) {
                uniform.insert(ph.value);
            }
        }
        for (i, inst) in p.blocks[b].insts.iter().enumerate() {
            if lds_read_group_uniform(b, i, inst) {
                safe_lds_reads.insert((b, i));
                for &(_, w) in &inst.writes {
                    uniform.insert(w);
                }
            } else if is_pure_uniform_op(b, i, inst) {
                for &(_, w) in &inst.writes {
                    uniform.insert(w);
                }
            }
        }
    }
    let branch_is_uniform = |br: usize, uniform: &HashSet<Value>| -> bool {
        let LaneExit::Branch { when, .. } = st.exits[br] else {
            return false;
        };
        st.bools.support(when).iter().all(|a| match *a {
            Atom::Uniform(v) | Atom::Lane(v) => uniform.contains(&v),
            _ => false,
        })
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order {
            for ph in &p.blocks[b].phis {
                if !uniform.contains(&ph.value) {
                    continue;
                }
                let args_ok = p.blocks[b]
                    .preds
                    .iter()
                    .zip(&ph.args)
                    .all(|(&pred, &arg)| rpo[pred] == usize::MAX || uniform.contains(&arg));
                let ctrl_ok = phi_ctrl[b].iter().all(|&br| branch_is_uniform(br, &uniform));
                if !args_ok || !ctrl_ok {
                    uniform.remove(&ph.value);
                    changed = true;
                }
            }
            for (i, inst) in p.blocks[b].insts.iter().enumerate() {
                if safe_lds_reads.contains(&(b, i)) {
                    continue;
                }
                if !inst.writes.iter().any(|&(_, w)| uniform.contains(&w)) {
                    continue;
                }
                if !inst_inputs_uniform(inst, &uniform) {
                    for &(_, w) in &inst.writes {
                        if uniform.remove(&w) {
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    if barrier_ctrl.iter().any(|&br| !branch_is_uniform(br, &uniform)) {
        if std::env::var_os("VICTORY_WAVE_WHY").is_some() {
            let mut bad: Vec<usize> = barrier_ctrl
                .iter()
                .copied()
                .filter(|&br| !branch_is_uniform(br, &uniform))
                .collect();
            bad.sort_unstable();
            for br in bad {
                let off = p.blocks[br].insts.last().map_or(p.blocks[br].offset, |i| i.machine.offset);
                let sup = match st.exits[br] {
                    LaneExit::Branch { when, .. } => format!("{:?}", st.bools.support(when)),
                    other => format!("{other:?}"),
                };
                eprintln!(
                    "WAVE64-UNIFORM-BARRIER reject B{br}@{off:#x} support={sup} safe_lds={} ctrl_count={}",
                    safe_lds_reads.len(),
                    barrier_ctrl.len()
                );
            }
        }
        return Err("multi-wave paired s_barrier is controlled by a non-uniform branch");
    }
    Ok(())
}

impl<'a> Lower<'a> {
    pub(super) fn paired_lds(&mut self, inst: &Inst, address: V, guard: Option<V>, dwords: u32) -> Result<(), Why> {
        let Fields::Ds { dst, data, offset0, offset1, .. } = &inst.fields else {
            return Err("a paired LDS operation");
        };
        let name = inst.name();
        let ext = super::super::paired_lds_ext_allowed();
        let allowed = if ext {
            supports_paired_lds_ext(name)
        } else {
            supports_paired_lds(name)
        };
        if !allowed {
            return Err("an LDS operation not supported by paired Wave64");
        }
        let pair = matches!(
            name,
            "ds_read2_b32" | "ds_write2_b32" | "ds_read2st64_b32" | "ds_write2st64_b32"
        );
        let scale = if name.contains("st64") { 256 } else { 4 };
        let offsets = if pair {
            [u32::from(*offset0) * scale, u32::from(*offset1) * scale]
        } else {
            [u32::from(*offset0) | u32::from(*offset1) << 8, 0]
        };
        let read = name.starts_with("ds_read");
        let cmpst = name == "ds_cmpst_rtn_b32";
        let rmw_rtn = paired_rmw_rtn(name);
        let rmw = paired_rmw(name).or(rmw_rtn);
        let returns = read || cmpst || rmw_rtn.is_some();
        let dst = if returns {
            let Some(Operand::Vector { reg, .. }) = dst else {
                return Err("an LDS result");
            };
            Some(*reg)
        } else {
            None
        };
        for (n, offset) in offsets.into_iter().take(if pair { 2 } else { 1 }).enumerate() {
            let value = if read {
                None
            } else {
                Some(self.vgprs(inst, data.get(n).ok_or("an LDS write")?, 1)?[0])
            };
            let cmp_store = if cmpst {
                Some(self.vgprs(inst, data.get(1).ok_or("an LDS compare")?, 1)?[0])
            } else {
                None
            };
            let c = self.cur;
            let off = self.s.m.i32(offset);
            let at = self.s.m.bin(c, Bin::Add, address, off);
            let two = self.s.m.i32(2);
            let index = self.s.m.bin(c, Bin::LShr, at, two);
            let bound = self.s.m.i32(dwords);
            let inside = self.s.m.cmp(c, pred::IULT, index, bound);
            let on = guard.map_or(inside, |g| self.s.m.bin(c, Bin::And, g, inside));
            let on = match self.paired_lds_sync {
                Some(sync) => self.s.m.bin(c, Bin::And, on, sync),
                None => on,
            };
            let join = self.begin_guarded(Some(on));
            let lds = self.s.lds();
            let ptr = self.s.m.element(self.cur, lds, index);
            if read {
                let result = self.s.m.load(self.cur, ptr);
                let zero = self.s.m.i32(0);
                let result = self.end_guarded(join, &[(result, zero)])[0];
                self.write(inst, Reg::V(dst.ok_or("an LDS result")? + n as u8), result, guard);
            } else if cmpst {
                let result = self.s.m.cmpxchg(
                    self.cur,
                    ptr,
                    value.ok_or("an LDS compare")?,
                    cmp_store.ok_or("an LDS compare")?,
                );
                let zero = self.s.m.i32(0);
                let result = self.end_guarded(join, &[(result, zero)])[0];
                self.write(inst, Reg::V(dst.ok_or("an LDS result")?), result, guard);
            } else if let Some(op) = rmw {
                let v0 = value.ok_or("an LDS atomic")?;
                let negated = match op {
                    Rmw::Add if host_max_wave() == 32 => self.s.m.negated(v0),
                    _ => None,
                };
                let result = match negated {
                    Some(x) => self.lds_sub_loop(ptr, x),
                    None => self.s.m.atomic(self.cur, op, ptr, v0),
                };
                if rmw_rtn.is_some() {
                    let zero = self.s.m.i32(0);
                    let result = self.end_guarded(join, &[(result, zero)])[0];
                    self.write(inst, Reg::V(dst.ok_or("an LDS result")?), result, guard);
                } else {
                    self.end_guarded(join, &[]);
                }
            } else {
                self.s.m.store(self.cur, ptr, value.ok_or("an LDS write")?);
                self.end_guarded(join, &[]);
            }
        }
        Ok(())
    }

    /// The paired form: makes the other console lane of this thread the one being lowered.
    pub(super) fn swap_lanes(&mut self) {
        let Some(t) = self.twin.as_deref_mut() else {
            return;
        };
        std::mem::swap(&mut self.vals, &mut t.vals);
        std::mem::swap(&mut self.floats, &mut t.floats);
        std::mem::swap(&mut self.bools, &mut t.bools);
        std::mem::swap(&mut self.lane_bits, &mut t.lane_bits);
        std::mem::swap(&mut self.lane_fail, &mut t.lane_fail);
        std::mem::swap(&mut self.mask_phis, &mut t.mask_phis);
        std::mem::swap(&mut self.pending_masks, &mut t.pending_masks);
        std::mem::swap(&mut self.data_phis, &mut t.data_phis);
        std::mem::swap(&mut self.handles, &mut t.handles);
        std::mem::swap(&mut self.strides, &mut t.strides);
        std::mem::swap(&mut self.clane, &mut t.clane);
        self.upper = !self.upper;
    }

    /// The paired form: `f` for each console lane of this thread, the lower one first; the lane
    /// being lowered stays the same.
    pub(super) fn both<T>(
        &mut self,
        mut f: impl FnMut(&mut Self) -> Result<T, Why>,
    ) -> Result<[T; 2], Why> {
        let was = self.upper;
        if was {
            self.swap_lanes();
        }
        let lo = f(self);
        self.swap_lanes();
        let hi = f(self);
        if !was {
            self.swap_lanes();
        }
        Ok([lo?, hi?])
    }

    /// The paired form: `lo` as the lower lane's value of `v`, `hi` as the upper lane's.
    fn put_lanes(&mut self, v: Value, lo: Val, hi: Val) {
        let (mine, other) = if self.upper { (hi, lo) } else { (lo, hi) };
        self.vals.insert(v, mine);
        if let Some(t) = self.twin.as_deref_mut() {
            t.vals.insert(v, other);
        }
    }

    /// Instruction `i` of IR block `b` in the paired form ([`with_paired_lanes`]), for both
    /// console lanes of the thread: what a lane does is lowered for the lower lane, then for
    /// the upper one, which keeps the console's order of the wave's instructions; scalar
    /// control (the title's barrier) and reads of other lanes once
    /// with what both lanes hold ([`Self::paired_cross`]). An LDS access that follows another
    /// gets a fence first unless both read: what one lane wrote (or still read) must not move
    /// past another lane's access the console made after it.
    pub(super) fn paired_inst(&mut self, b: usize, i: usize) -> Result<(), Stop> {
        let inst: &'a Inst = &self.x.p.blocks[b].insts[i];
        if matches!(inst.fields, Fields::Ds { gds: true, .. }) {
            return Err(unsupported(inst.machine.offset, "GDS"));
        }
        let name = inst.name();
        if matches!(inst.fields, Fields::Smem { .. })
            && (name.contains("store") || name.contains("atomic"))
        {
            return Err(unsupported(
                inst.machine.offset,
                "a scalar memory write in paired Wave64",
            ));
        }
        if matches!(inst.fields, Fields::Sopp { .. }) {
            self.inst(b, i)?;
            self.mirror(inst);
            return Ok(());
        }
        let cross = match name {
            "v_readlane_b32" | "ds_bpermute_b32" => true,
            // (not a waterfall loop's read, the lane's own dword: `Self::valu`)
            "v_readfirstlane_b32" => !inst
                .writes
                .first()
                .is_some_and(|w| self.x.res.waterfall.reads.contains(&w.1)),
            _ => false,
        };
        if cross {
            if let Err(why) = self.paired_cross(inst, b, i) {
                for &(_, w) in &inst.writes {
                    self.put_lanes(w, Val::Missing(why), Val::Missing(why));
                }
            }
            return Ok(());
        }
        let mut post_lds_fence = false;
        if accesses_lds(inst) {
            let write = !name.starts_with("ds_read");
            if write || self.lds_last != Some(false) {
                if self.paired_multi {
                    // Multi-wave paired: waves can run disjoint branches/loops between explicit
                    // s_barriers, so never emit SYNC_THREAD_GROUP here. Order TGSM visibility
                    // with GroupMemoryBarrier (mode 8) + an intra-wave waveAnyTrue warp sync.
                    self.lds_fence(self.cur);
                    let [g_lo, g_hi] = self
                        .both(|l| l.guard(b, i))
                        .map_err(|w| unsupported(inst.machine.offset, w))?;
                    let c = self.cur;
                    let sync_in = match (g_lo, g_hi) {
                        (Some(a), Some(b)) => self.s.m.bin(c, Bin::Or, a, b),
                        _ => {
                            let lane = self.s.op(
                                c,
                                "waveGetLaneIndex",
                                Attr::ReadOnly,
                                self.s.t.i32,
                                111,
                                &[],
                            );
                            let zero = self.s.m.i32(0);
                            self.s.m.cmp(c, pred::EQ, lane, zero)
                        }
                    };
                    self.s.flags |= flags::WAVE_OPS;
                    let sync = self.s.op(
                        c,
                        "waveAnyTrue",
                        Attr::NoUnwind,
                        self.s.t.i1,
                        113,
                        &[sync_in],
                    );
                    self.paired_lds_sync = Some(sync);
                } else {
                    self.group_sync(self.cur);
                }
            }
            post_lds_fence = self.paired_multi && write;
            self.lds_last = Some(write);
        }
        let r_lo = self.inst(b, i);
        let r = match r_lo {
            Ok(()) => {
                self.swap_lanes();
                let r_hi = self.inst(b, i);
                self.swap_lanes();
                r_hi
            }
            Err(e) => Err(e),
        };
        self.paired_lds_sync = None;
        if r.is_ok() && post_lds_fence {
            self.lds_fence(self.cur);
        }
        r
    }

    /// The paired form: what `inst` wrote in the lane being lowered, for the other lane too (a
    /// scalar result, the same in both).
    fn mirror(&mut self, inst: &Inst) {
        let Some(t) = self.twin.as_deref_mut() else {
            return;
        };
        for &(_, w) in &inst.writes {
            if let Some(&v) = self.vals.get(&w) {
                t.vals.insert(w, v);
            }
        }
    }

    /// The paired form: an instruction that reads other lanes of the console wave, any of its
    /// 64: `v_readlane_b32` and `v_readfirstlane_b32` (scalar results, the same in both lanes of
    /// the thread). `ds_bpermute_b32` stays within its own 32-lane half on GFX10.
    /// Lane n and lane n + 32 are the lower and the upper lane of host lane n.
    fn paired_cross(&mut self, inst: &Inst, b: usize, i: usize) -> Result<(), Why> {
        self.cross_lane(false)?;
        let c = self.cur;
        let (k31, k32, z) = (self.s.m.i32(31), self.s.m.i32(32), self.s.m.i32(0));
        // a lane's value from the lower or upper value of the host lane `at` (of 0..63)
        let pick = |l: &mut Self, lo: V, hi: V, at: V| {
            let host = l.s.m.bin(c, Bin::And, at, k31);
            let upper = l.s.m.bin(c, Bin::And, at, k32);
            let upper = l.s.m.cmp(c, pred::NE, upper, z);
            let (lo, hi) = (l.read_lane(lo, host), l.read_lane(hi, host));
            l.s.m.select(c, upper, hi, lo)
        };
        match inst.name() {
            "v_readlane_b32" => {
                // the lane: a scalar or a constant
                if inst.reads.iter().any(|r| self.lane_scalars.contains(&r.1)) {
                    return Err("a paired lane read with a lane-varying scalar index");
                }
                let lane = self.src(inst, 1)?;
                let [lo, hi] = self.both(|l| l.src(inst, 0))?;
                let r = pick(self, lo, hi, lane);
                self.write_i(inst, r, None)?;
            }
            "v_readfirstlane_b32" => {
                let [(lo, in_lo), (hi, in_hi)] = self.both(|l| {
                    let x = l.src(inst, 0)?;
                    let guard = l.guard(b, i)?;
                    Ok(l.first_lane(x, guard))
                })?;
                // the first lane in EXEC is a lower one if there is one; with none, lane 0
                let hi = self.s.m.select(c, in_hi, hi, lo);
                let r = self.s.m.select(c, in_lo, lo, hi);
                self.write_i(inst, r, None)?;
            }
            _ => {
                // GFX10 bpermute addresses only the destination lane's own half.
                // An inactive source lane supplies zero.
                let Fields::Ds {
                    dst: Some(Operand::Vector { reg, .. }),
                    addr: Some(addr),
                    data,
                    offset0,
                    offset1,
                    ..
                } = &inst.fields
                else {
                    return Err("a permute's operands");
                };
                let data = data.first().ok_or("a permute source")?;
                let offset = u32::from(*offset0) | u32::from(*offset1) << 8;
                let [(from_lo, x_lo, g_lo), (from_hi, x_hi, g_hi)] = self.both(|l| {
                    let at = l.vgprs(inst, addr, 1)?[0];
                    let x = l.vgprs(inst, data, 1)?[0];
                    let guard = l.guard(b, i)?;
                    let (o, two) = (l.s.m.i32(offset), l.s.m.i32(2));
                    let at = l.s.m.bin(c, Bin::Add, at, o);
                    let from = l.s.m.bin(c, Bin::LShr, at, two);
                    let x = match guard {
                        Some(g) => l.s.m.select(c, g, x, z),
                        None => x,
                    };
                    Ok((from, x, guard))
                })?;
                let from_lo = self.s.m.bin(c, Bin::And, from_lo, k31);
                let from_hi = self.s.m.bin(c, Bin::And, from_hi, k31);
                let read = [self.read_lane(x_lo, from_lo), self.read_lane(x_hi, from_hi)];
                let guards = [g_lo, g_hi];
                let reg = *reg;
                self.both(|l| {
                    let n = usize::from(l.upper);
                    l.write(inst, Reg::V(reg), read[n], guards[n]);
                    Ok(())
                })?;
                return Ok(());
            }
        }
        self.mirror(inst);
        Ok(())
    }

    /// [`Self::section_inst`] in the paired form: a value over the wave's lanes takes both
    /// lanes of every thread ([`Self::paired_shape`]), a lane's own value each lane's.
    pub(super) fn paired_section_inst(&mut self, b: usize, i: usize, start: usize) {
        use super::super::wave::Shape;
        const UNKNOWN: Why = "a whole-wave section step the simulation does not follow";
        let inst = &self.x.p.blocks[b].insts[i];
        for &(_, w) in &inst.writes {
            let shape = match self.section_out.contains(&w) {
                true => self.sections[&b][&start].shapes.get(&w).copied(),
                false => None,
            };
            // A value that leaves the section with no shape but that nothing after it sees
            // (a reduction's scratch partial sums, which the next tree overwrites in every
            // lane before reading: [`super::paired_fp32::unseen_after`]): any value will do.
            // This line's IR names a register's old value as read by every write to it, so
            // without this the next section's replay reads a missing value (5dc3b25986622949:
            // the FP64 count's partial sums in v2-v5, then the FP32 count s15).
            if shape.is_none()
                && self.section_out.contains(&w)
                && let Some(&(reg, _)) = inst.writes.iter().find(|x| x.1 == w)
                && super::paired_fp32::unseen_after(
                    self.x.p,
                    &self.sections,
                    (b, start, self.sections[&b][&start].end),
                    reg,
                    w,
                )
            {
                let z = self.s.m.i32(0);
                self.put_lanes(w, Val::I32(z), Val::I32(z));
                continue;
            }
            if shape.is_none() && self.section_out.contains(&w) && std::env::var_os("VICTORY_WAVE_WHY").is_some() {
                eprintln!(
                    "WAVE64-PAIRS {} at {:#x} leaves {w:?} unknown and seen later",
                    inst.name(),
                    inst.machine.offset
                );
            }
            let made = match shape {
                None => Err(UNKNOWN),
                Some(Shape::ActiveF64(lo, hi, mask, high)) => {
                    self.paired_f64_constant_sum(b, start, lo, hi, mask, high)
                }
                Some(sh @ (Shape::Active(..) | Shape::Prefix(..))) => self.paired_shape(sh),
                Some(sh) => self.both(|l| l.shape(sh, false)),
            };
            match made {
                Ok([lo, hi]) => self.put_lanes(w, Val::I32(lo), Val::I32(hi)),
                Err(why) => self.put_lanes(w, Val::Missing(why), Val::Missing(why)),
            }
        }
    }

    /// A section's 64-bit float sum over the console wave whose every term is one constant
    /// with exact sums ([`super::paired_fp32::exact_f64_term`]): the number of lanes in the
    /// mask, both lanes of every thread, times the constant; +0.0 for none. Any other paired
    /// FP64 sum is refused: its additions round, so their order counts.
    fn paired_f64_constant_sum(
        &mut self,
        b: usize,
        start: usize,
        lo: Value,
        hi: Value,
        mask: Value,
        high: bool,
    ) -> Result<[V; 2], Why> {
        use super::super::wave::Op;
        let term = super::paired_fp32::exact_f64_term(self.x.p, b, start, lo, hi)
            .ok_or("a paired FP64 reduction")?;
        let &m = self
            .x
            .st
            .masks
            .get(&mask)
            .ok_or("a wave reduction's untracked mask")?;
        let c = self.cur;
        let [lo_on, hi_on] = self.both(|l| {
            let on = l.boolean(m, c)?;
            let (one, zero) = (l.s.m.i32(1), l.s.m.i32(0));
            Ok(l.s.m.select(c, on, one, zero))
        })?;
        self.s.flags |= flags::WAVE_OPS;
        let lo_n = self.host_wave_op(Op::AddU, lo_on, false, None)?;
        let hi_n = self.host_wave_op(Op::AddU, hi_on, false, None)?;
        let n = self.s.m.bin(c, Bin::Add, lo_n, hi_n);
        let zero = self.s.m.i32(0);
        if term == 0 {
            return Ok([zero, zero]);
        }
        self.s.flags |= flags::DOUBLES;
        let f64t = self.s.m.double();
        let i32t = self.s.t.i32;
        let split_ty = self
            .s
            .m
            .named_struct("dx.types.splitdouble", vec![i32t, i32t]);
        let (klo, khi) = (self.s.m.i32(term as u32), self.s.m.i32((term >> 32) as u32));
        let k = self
            .s
            .op(c, "makeDouble.f64", Attr::ReadNone, f64t, 101, &[klo, khi]);
        let f32t = self.s.t.f32;
        let count = self.s.m.cast(c, Cast::SiToFp, n, f32t);
        let count = self.s.m.cast(c, Cast::FpExt, count, f64t);
        // (exact: n is at most 64 and the term has at most 47 significant bits)
        let sum = self.s.m.bin(c, Bin::Mul, count, k);
        let split = self
            .s
            .op(c, "splitDouble.f64", Attr::ReadNone, split_ty, 102, &[sum]);
        let word = self.s.m.extract(c, split, u32::from(high));
        let none = self.s.m.cmp(c, pred::EQ, n, zero);
        let r = self.s.m.select(c, none, zero, word);
        Ok([r, r])
    }

    /// The first `steps` levels of [`Self::half_sum`]'s tree over this host wave: its lanes'
    /// sum when they are all of its waves' lanes (6 steps for 64, 5 for 32), in the low half;
    /// the high half lane 0's.
    pub(super) fn half_tree(&mut self, x: V, steps: u32) -> V {
        let c = self.cur;
        let i32t = self.s.t.i32;
        let lane = self
            .s
            .op(c, "waveGetLaneIndex", Attr::ReadOnly, i32t, 111, &[]);
        let mut sum = x;
        for step in 0..steps {
            let bit = self.s.m.i32(1 << step);
            let partner = self.s.m.bin(c, Bin::Xor, lane, bit);
            let theirs = self.read_lane(sum, partner);
            sum = self.add_halves(sum, theirs);
        }
        let (high, low, zero) = (
            self.s.m.i32(0xFFFF_0000),
            self.s.m.i32(0xFFFF),
            self.s.m.i32(0),
        );
        let first = self.read_lane(x, zero);
        let first = self.s.m.bin(c, Bin::And, first, high);
        let sum = self.s.m.bin(c, Bin::And, sum, low);
        self.s.m.bin(c, Bin::Or, first, sum)
    }

    /// The last addition of [`Self::half_sum`]'s tree: the sums of a console wave's two halves
    /// (from [`Self::half_tree`]), with the high half of the lower one's (lane 0's).
    pub(super) fn join_half_sums(&mut self, lo: V, hi: V) -> V {
        let c = self.cur;
        let total = self.add_halves(lo, hi);
        let (high, low) = (self.s.m.i32(0xFFFF_0000), self.s.m.i32(0xFFFF));
        let total = self.s.m.bin(c, Bin::And, total, low);
        let first = self.s.m.bin(c, Bin::And, lo, high);
        self.s.m.bin(c, Bin::Or, first, total)
    }

    fn host_wave_op(
        &mut self,
        op: super::super::wave::Op,
        arg: V,
        float: bool,
        prefix: Option<bool>,
    ) -> Result<V, Why> {
        use super::super::wave::Op;
        let c = self.cur;
        let (i32t, f32t) = (self.s.t.i32, self.s.t.f32);
        let ty = if float { f32t } else { i32t };
        let sfx = if float { "f32" } else { "i32" };
        Ok(match (op, prefix) {
            (Op::AddU | Op::AddF, Some(inclusive)) => {
                let (k0, k1) = (self.s.m.i8(0), self.s.m.i8(1));
                let r = self.s.op(
                    c,
                    &format!("wavePrefixOp.{sfx}"),
                    Attr::NoUnwind,
                    ty,
                    121,
                    &[arg, k0, k1],
                );
                if inclusive {
                    self.s.m.bin(c, Bin::Add, r, arg)
                } else {
                    r
                }
            }
            (_, Some(_)) => return Err("a wave prefix of an operation other than a sum"),
            (Op::Or | Op::And | Op::Xor, None) => {
                let k = self.s.m.i8(match op {
                    Op::And => 0,
                    Op::Or => 1,
                    _ => 2,
                });
                self.s
                    .op(c, "waveActiveBit.i32", Attr::NoUnwind, i32t, 120, &[arg, k])
            }
            (_, None) => {
                let (code, unsigned) = match op {
                    Op::AddU => (0, 1),
                    Op::AddF => (0, 0),
                    Op::MinU => (2, 1),
                    Op::MaxU => (3, 1),
                    Op::MinI | Op::MinF => (2, 0),
                    _ => (3, 0),
                };
                let (k, u) = (self.s.m.i8(code), self.s.m.i8(unsigned));
                self.s.op(
                    c,
                    &format!("waveActiveOp.{sfx}"),
                    Attr::NoUnwind,
                    ty,
                    119,
                    &[arg, k, u],
                )
            }
        })
    }

    /// The results of a reduction by `op` (`float`: floats, else bits) over the two halves of
    /// a console wave, joined into the wave's.
    fn join_halves(&mut self, op: super::super::wave::Op, lo: V, hi: V, float: bool) -> V {
        use super::super::wave::Op;
        let c = self.cur;
        let ty = if float { self.s.t.f32 } else { self.s.t.i32 };
        let sfx = if float { "f32" } else { "i32" };
        match op {
            Op::AddU | Op::AddF => self.s.m.bin(c, Bin::Add, lo, hi),
            Op::Or => self.s.m.bin(c, Bin::Or, lo, hi),
            Op::And => self.s.m.bin(c, Bin::And, lo, hi),
            Op::Xor => self.s.m.bin(c, Bin::Xor, lo, hi),
            _ => {
                // FMax 35, FMin 36, IMax 37, IMin 38, UMax 39, UMin 40
                let code = match op {
                    Op::MaxF => 35,
                    Op::MinF => 36,
                    Op::MinU => 40,
                    Op::MaxU => 39,
                    Op::MinI => 38,
                    _ => 37,
                };
                self.s.op(
                    c,
                    &format!("binary.{sfx}"),
                    Attr::ReadNone,
                    ty,
                    code,
                    &[lo, hi],
                )
            }
        }
    }

    /// [`Self::shape`] of a reduction or prefix in the paired form, over the console wave's 64
    /// lanes: for the lower and the upper lane of this thread. Each half is a host wave
    /// operation over the lower or the upper lanes, and the halves join as two host waves' do
    /// in `shape`: a reduction of the two results, a prefix of the upper lanes after the lower
    /// lanes' total.
    fn paired_shape(&mut self, shape: super::super::wave::Shape) -> Result<[V; 2], Why> {
        use super::super::wave::{Op, Shape};
        let (op, src, mask, ident, prefix) = match shape {
            Shape::ActiveF64(..) => return Err("a paired FP64 reduction"),
            Shape::Prefix(Op::AddF | Op::AddH | Op::MinF | Op::MaxF, ..) => {
                return Err("a paired floating-point prefix");
            }
            Shape::Active(op, src, mask, ident) => (op, src, mask, ident, None),
            Shape::Prefix(op, src, mask, ident, inclusive) => {
                (op, src, mask, ident, Some(inclusive))
            }
            _ => return Err("a whole-wave section value of another shape"),
        };
        let &m = self
            .x
            .st
            .masks
            .get(&mask)
            .ok_or("a wave reduction's untracked mask")?;
        let c = self.cur;
        let [lo, hi] = self.both(|l| {
            let on = l.boolean(m, c)?;
            let x = l.i32_of(src)?;
            let id = l.s.m.i32(ident);
            Ok(l.s.m.select(c, on, x, id))
        })?;
        self.s.flags |= flags::WAVE_OPS;
        if op == Op::AddH {
            if prefix.is_some() {
                return Err("a wave prefix of an operation other than a sum");
            }
            let (lo, hi) = (self.half_tree(lo, 5), self.half_tree(hi, 5));
            let r = self.join_half_sums(lo, hi);
            return Ok([r, r]);
        }
        if matches!(op, Op::AddF | Op::MinF | Op::MaxF) {
            return Err("a floating-point reduction without an exact paired tree");
        }
        let r = match prefix {
            Some(inclusive) => {
                let mine = self.host_wave_op(op, lo, false, Some(inclusive))?;
                let theirs = self.host_wave_op(op, hi, false, Some(inclusive))?;
                let below = self.host_wave_op(op, lo, false, None)?;
                [mine, self.s.m.bin(c, Bin::Add, theirs, below)]
            }
            None => {
                let lo = self.host_wave_op(op, lo, false, None)?;
                let hi = self.host_wave_op(op, hi, false, None)?;
                let r = self.join_halves(op, lo, hi, false);
                [r, r]
            }
        };
        Ok(r)
    }
}
