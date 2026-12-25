//! Coordinate analysis, evaluation and routing for a fixed set of inputs.
//! A piece with inferred length gets a measurement pass on the same inputs.
use super::loading::{LoadedTarget, load_target};
use super::*;

mod analysis;
mod routing;

/// Score evaluation can report independent failures. Routing must skip only
/// the declarations that depend on them, then report the combined diagnostics.
struct Evaluated {
    spine: FormSpine,
    lowered: LoweredParts,
    eval: Evaluator,
    failed_lets: BTreeSet<NodeKey>,
    check_assertions: Vec<CheckAssertionResult>,
    diagnostics: Vec<Diagnostic>,
}

use analysis::{BoundProject, analyze};

/// [`compile_target`] reading and filling `memo` (see [`crate::CompileSession`]).
pub(crate) fn compile_target_with(
    path: &Path,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let load_start = Instant::now();
    let parsed = memo.query_db.parse_time();
    let input = load_target(path, &mut memo.costs, &mut memo.query_db)?;
    memo.costs.parse += memo.query_db.parse_time() - parsed;
    memo.costs.load = load_start.elapsed().saturating_sub(memo.costs.parse);
    compile(&input, memo)
}

/// [`compile_source_str`] reading and filling `memo`.
pub(crate) fn compile_source_str_with(
    file: &str,
    src: &str,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile(&LoadedTarget::single(file, src), memo)
}

/// Compiles an in-memory source set (see [`crate::CompileSession::compile_snapshot`]) reading
/// and filling `memo`.
pub(crate) fn compile_snapshot_with(
    source: &SourceSnapshot,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile(&LoadedTarget::from_snapshot(source), memo)
}

/// What one compile pass produced.
enum PassOutcome {
    Done(Box<CompiledWorkspace>),
    /// The piece has no `form`; its parts need this many bars.
    Measured(u32),
}

/// Compiles on a thread with [`DEEP_EVAL_STACK_BYTES`] of stack, so `.mz`
/// recursion may nest [`crate::eval::DEEP_CALL_LIMIT`] calls and runaway recursion ends in a
/// diagnostic instead of overflowing the caller's stack.
pub(super) fn compile(
    input: &LoadedTarget,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    on_deep_stack(|| compile_on_this_thread(input, memo)).map_err(|e| {
        vec![io_diag(
            &input.target_path,
            format!("could not start the evaluation thread: {e}"),
        )]
    })?
}

thread_local! {
    /// Set on a thread [`on_deep_stack`] started.
    static ON_DEEP_STACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` on a thread with [`DEEP_EVAL_STACK_BYTES`] of stack and waits for it; on
/// such a thread already, runs it in place. The thread is scoped, so `f` may borrow
/// from the caller.
pub(crate) fn on_deep_stack<R: Send>(f: impl FnOnce() -> R + Send) -> std::io::Result<R> {
    if ON_DEEP_STACK.with(std::cell::Cell::get) {
        return Ok(f());
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("mz-eval".to_owned())
            .stack_size(DEEP_EVAL_STACK_BYTES)
            .spawn_scoped(scope, move || {
                ON_DEEP_STACK.with(|on| on.set(true));
                f()
            })?;
        Ok(handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

fn compile_on_this_thread(
    input: &LoadedTarget,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let mut pass = |main_bars| compile_pass(input, main_bars, memo);
    match pass(None)? {
        PassOutcome::Done(ws) => Ok(*ws),
        // A piece without `form` is as long as its longest part. Compile again
        // at that length so every section query and span agrees with it.
        PassOutcome::Measured(bars) => match pass(Some(bars))? {
            PassOutcome::Done(ws) => Ok(*ws),
            PassOutcome::Measured(_) => unreachable!("a fixed length is not measured again"),
        },
    }
}

fn compile_pass(
    input: &LoadedTarget,
    main_bars: Option<u32>,
    memo: &mut CompileMemo,
) -> Result<PassOutcome, Vec<Diagnostic>> {
    let root_dir = input.root_dir.as_path();
    let target_path = input.target_path.as_path();
    let context = &input.context;
    let sources = &input.sources;
    let loaded_files = &input.loaded_files;
    let CompileMemo {
        costs,
        query_db,
        patches: patch_memo,
        bodies: body_memo,
    } = memo;
    let mut project = analyze(input, query_db, body_memo, costs)?;
    let decls = &project.decls;
    let scopes = &project.scopes;
    let dep_graph = &project.dep_graph;
    let mut diagnostics = Vec::new();
    let evaluation_start = Instant::now();
    let ModuleEval {
        mut eval,
        deferred_lets,
        mut failed_lets,
    } = evaluate_modules(
        root_dir,
        &project.analyses,
        decls,
        scopes,
        dep_graph,
        &context.sibling_index,
        main_bars,
        patch_memo,
        &mut project.patches,
        &mut diagnostics,
    );
    for w in project.scope_warnings.drain(..) {
        push_unique(&mut eval.warnings, w);
    }

    // A failed `let` holds back only what reads it: every independent part,
    // track and check is still evaluated, so all errors show in one run.
    let held_by = Holds { scopes, dep_graph };
    let blocked =
        |mod_key: &str, item: Item, failed: &BTreeSet<NodeKey>, missing: &BTreeSet<String>| {
            held_by.blocked(mod_key, item, failed, missing)
        };
    let Some(mut spine) = settle_spine(
        decls,
        &held_by,
        &failed_lets,
        main_bars,
        &mut eval,
        &mut diagnostics,
    ) else {
        annotate_spine_shadowed_errors(&mut diagnostics, scopes, root_dir);
        return Err(diagnostics);
    };
    // A piece without `form` is first lowered open-ended to measure it.
    let open_end = decls.form.is_none() && main_bars.is_none();
    costs.bindings += evaluation_start.elapsed();
    let part_start = Instant::now();
    let lowered = lower_parts(
        &decls.parts,
        &decls.tracks,
        &decls.overrides,
        deferred_lets,
        &mut failed_lets,
        &held_by,
        &project.module_keys,
        project.partial_project,
        &context.sibling_index,
        open_end,
        &mut spine,
        &mut eval,
        body_memo,
        &mut diagnostics,
    );

    costs.parts += part_start.elapsed();
    if open_end {
        costs.evaluation += evaluation_start.elapsed();
        // Whole bars up to the end of the longest part; an empty piece keeps
        // the placeholder length.
        // The one section after any pickup.
        let main = spine.sections.last().expect("a piece has a section");
        let bar = main.meter.bar_ticks().0.max(1);
        let mut end = lowered.written_end.0;
        for part in lowered.parts.values() {
            for ScoreEvent::Voicing { at, dur, .. } in &part.events {
                end = end.max(at.0 + dur.0);
            }
        }
        let end = end - main.span.start.0;
        let placeholder = main.bars().len() as u32;
        let bars = if end > 0 {
            ((end + bar - 1) / bar) as u32
        } else {
            placeholder
        };
        return Ok(PassOutcome::Measured(bars.max(1)));
    }

    // Phase 6: Evaluate programmatic `check <bool_expr>` assertions.
    // A false assertion is recorded, not raised: it fails `mz check` without
    // blocking evaluation or rendering.
    let mut check_assertions: Vec<CheckAssertionResult> = Vec::new();
    let mut check_errors = Vec::new();
    for (mod_key, chk) in &decls.checks {
        let CheckKind::Assert { expr, message } = &chk.kind else {
            continue;
        };
        if blocked(
            mod_key,
            Item::Check(chk.clone()),
            &failed_lets,
            &lowered.missing_parts,
        ) {
            continue;
        }
        let mut eval_arg = |expr: &Expr| {
            eval.eval_in_module(mod_key, expr, &Scope::new())
                .map_err(|err| err.to_string())
        };
        let line = sources.get(Path::new(mod_key)).map_or(0, |src| {
            let end = (chk.span.start as usize).min(src.len());
            1 + src.as_bytes()[..end]
                .iter()
                .filter(|b| **b == b'\n')
                .count() as u32
        });
        let location = SourceLocation {
            file: mod_key.clone(),
            span: chk.span,
        };
        match evaluate_assertion(expr, message.as_ref(), location, line, &mut eval_arg) {
            Ok(result) => check_assertions.push(result),
            Err(mut err) => {
                // An evaluation failure keeps the evaluator's code.
                if let crate::check_rules::CheckErrorKind::AssertionEval { message, code } =
                    &mut err.kind
                    && let Some(failure) = eval.take_error()
                    && failure.message == *message
                {
                    *code = failure.kind.code();
                }
                check_errors.push(err);
            }
        }
    }
    diagnostics.extend(check_errors.into_iter().map(CheckError::into_diagnostic));
    // `mz eval <file> <expr>`: the expression sees what the target file sees.
    crate::eval_probe::run_pending(&mut eval, target_path, loaded_files, sources);

    costs.evaluation += evaluation_start.elapsed();
    let result = Evaluated {
        spine,
        lowered,
        eval,
        failed_lets,
        check_assertions,
        diagnostics,
    };
    routing::publish(input, project, result, costs)
        .map(Box::new)
        .map(PassOutcome::Done)
}
