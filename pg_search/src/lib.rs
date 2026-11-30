// Copyright (c) 2023-2025 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.
#![recursion_limit = "512"]

mod aggregate;
mod api;
mod bootstrap;
mod index;
mod postgres;
mod query;
mod schema;

pub mod gucs;
pub mod parallel_worker;

use self::postgres::customscan;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::*;

// 规划器钩子静态变量
static mut ORIGINAL_PLANNER_HOOK: Option<pg_sys::planner_hook_type> = None;

/// The prefix applied to tantivy fields that are actually Postgres expressions.
pub const PG_SEARCH_PREFIX: &str = "_pg_search_";

/// Postgres' value for a `norm_selec` that hasn't been assigned
const UNASSIGNED_SELECTIVITY: f64 = -1.0;

/// A hardcoded value when we can't figure out a good selectivity value
const UNKNOWN_SELECTIVITY: f64 = 0.00001;

/// A hardcoded value for parameterized plan queries
const PARAMETERIZED_SELECTIVITY: f64 = 0.10;

/// The selectivity value indicating the entire relation will be returned
const FULL_RELATION_SELECTIVITY: f64 = 1.0;

/// An arbitrary value for what it costs for a plan with one of our operators (@@@) to do whatever
/// initial work it needs to do (open tantivy index, start the query, etc).  The value is largely
/// meaningless but we should be honest that do _something_.
const DEFAULT_STARTUP_COST: f64 = 10.0;

pgrx::pg_module_magic!();

extension_sql!(
    r#"
        GRANT ALL ON SCHEMA paradedb TO PUBLIC;
        GRANT ALL ON SCHEMA pdb TO PUBLIC;
    "#,
    name = "paradedb_grant_all",
    finalize
);

/// Initializes option parsing
#[allow(clippy::missing_safety_doc)]
#[allow(non_snake_case)]
#[pg_guard]
pub unsafe extern "C-unwind" fn _PG_init() {
    // initialize environment logging (to stderr) for dependencies that do logging
    // we can't implement our own logger that sends messages to Postgres `ereport()` because
    // of threading concerns
    std::env::set_var("RUST_LOG", "warn");
    std::env::set_var("RUST_LOG_STYLE", "never");
    env_logger::init();

    if cfg!(not(feature = "pg17")) && !pg_sys::process_shared_preload_libraries_in_progress {
        error!("pg_search must be loaded via shared_preload_libraries. Add 'pg_search' to shared_preload_libraries in postgresql.conf and restart Postgres.");
    }

    postgres::options::init();
    gucs::init();

    #[cfg(not(feature = "pg17"))]
    postgres::fake_aminsertcleanup::register();

    #[allow(static_mut_refs)]
    #[allow(deprecated)]
    customscan::register_rel_pathlist(customscan::pdbscan::PdbScan);
    customscan::register_upper_path(customscan::aggregatescan::AggregateScan);

    // Install query planner hook to optimize cross-table OR conditions
    install_planner_hook();
}

#[pg_extern]
fn random_words(num_words: i32) -> String {
    use rand::Rng;

    let mut rng = rand::rng();
    let letters = "abcdefghijklmnopqrstuvwxyz";
    let mut result = String::new();

    for _ in 0..num_words {
        // Choose a random word length between 3 and 7.
        let word_length = rng.random_range(3..=7);
        let mut word = String::new();

        for _ in 0..word_length {
            // Pick a random letter from the letters string.
            let random_index = rng.random_range(0..letters.len());
            // Safe to use .unwrap() because the index is guaranteed to be valid.
            let letter = letters.chars().nth(random_index).unwrap();
            word.push(letter);
        }
        result.push_str(&word);
        result.push(' ');
    }
    result.trim_end().to_string()
}

/// This module is required by `cargo pgrx test` invocations.
/// It must be visible at the root of your extension crate.
#[cfg(test)]
pub mod pg_test {
    pub fn setup(_options: Vec<&str>) {
        // perform one-off initialization when the pg_test framework starts
    }

    pub fn postgresql_conf_options() -> Vec<&'static str> {
        // return any postgresql.conf settings that are required for your tests

        let mut options: Vec<&'static str> = Vec::new();

        if cfg!(not(feature = "pg17")) {
            options.push("shared_preload_libraries='pg_search'");
            options.push("log_statement='all'");
        }

        options
    }
}

/// Install query planner hook
unsafe fn install_planner_hook() {
    #[allow(static_mut_refs)]
    if ORIGINAL_PLANNER_HOOK.is_none() {
        ORIGINAL_PLANNER_HOOK = Some(pg_sys::planner_hook);
        pg_sys::planner_hook = Some(pg_search_planner_hook);
    }
}

/// ParadeDB query planner hook for checking distributed query compatibility
#[pg_guard]
#[cfg(feature = "cbdb")]
unsafe extern "C-unwind" fn pg_search_planner_hook(
    parse: *mut pg_sys::Query,
    query_string: *const std::os::raw::c_char,
    cursor_options: i32,
    bound_params: pg_sys::ParamListInfo,
    optimizer_options: *mut pg_sys::OptimizerOptions,
) -> *mut pg_sys::PlannedStmt {
    // Call original planner
    #[allow(static_mut_refs)]
    let planned_stmt = if let Some(Some(original_hook)) = ORIGINAL_PLANNER_HOOK {
        original_hook(parse, query_string, cursor_options, bound_params, optimizer_options)
    } else {
        pg_sys::standard_planner(parse, query_string, cursor_options, bound_params, optimizer_options)
    };

    // Reject `@@@` evaluated on rows moved by a Motion (skip only for EXPLAIN without ANALYZE)
    if !should_skip_motion_check(parse) {
        check_for_motion_nodes(planned_stmt);
    }

    planned_stmt
}

/// ParadeDB query planner hook for checking distributed query compatibility
#[pg_guard]
#[cfg(not(feature = "cbdb"))]
unsafe extern "C-unwind" fn pg_search_planner_hook(
    parse: *mut pg_sys::Query,
    query_string: *const std::os::raw::c_char,
    cursor_options: i32,
    bound_params: pg_sys::ParamListInfo,
) -> *mut pg_sys::PlannedStmt {
    // Call original planner
    #[allow(static_mut_refs)]
    let planned_stmt = if let Some(Some(original_hook)) = ORIGINAL_PLANNER_HOOK {
        original_hook(parse, query_string, cursor_options, bound_params)
    } else {
        pg_sys::standard_planner(parse, query_string, cursor_options, bound_params)
    };

    // Reject `@@@` evaluated on rows moved by a Motion (skip only for EXPLAIN without ANALYZE)
    if !should_skip_motion_check(parse) {
        check_for_motion_nodes(planned_stmt);
    }

    planned_stmt
}

/// Reject a plan that evaluates a `@@@` condition on rows that a Motion has moved.
///
/// Outside of our custom scan, `@@@` runs `paradedb.search_with_query_input()`, which tests the
/// row's key field against the matches in the *local* segment's index.  That only works while the
/// row is still on the segment that stores it.  After a Motion -- including a Gather to the
/// coordinator, whose index is empty -- the lookup silently misses and rows are dropped.
///
/// Plans that move rows only after the search (e.g. a GROUP BY or JOIN on top of a ParadeDB scan)
/// are fine, and so are queries that don't use pg_search at all.
unsafe fn check_for_motion_nodes(planned_stmt: *mut pg_sys::PlannedStmt) {
    if planned_stmt.is_null() || (*planned_stmt).planTree.is_null() {
        return;
    }

    let check = MotionCheck::new(planned_stmt);
    if !plan_roots(planned_stmt).into_iter().any(|root| check.has_motion(root)) {
        return;
    }

    // pg_search can be preloaded without being installed in this database
    if pg_sys::get_namespace_oid(c"paradedb".as_ptr(), true) == pg_sys::Oid::INVALID {
        return;
    }

    // SubPlans and InitPlans are reached through the nodes that run them.  A key that is still an
    // unresolved PARAM_EXEC up here is not a row of this query, so there's nothing to check.
    check.check_plan(
        (*planned_stmt).planTree,
        crate::api::operator::anyelement_query_input_procoid(),
    );
}

/// The key field of a `@@@` evaluated by some plan node.
enum SearchKey {
    /// An expression in terms of the evaluating node's own inputs.
    Expr(*mut pg_sys::Node),
    /// A PARAM_EXEC param that a NestLoop or SubPlan further up sets from one of its rows.
    Param(i32),
}

struct MotionCheck {
    stmt: *mut pg_sys::PlannedStmt,
    /// ShareInputScan producers by share_id; consumers have no subtree of their own.
    share_producers: std::collections::HashMap<i32, *mut pg_sys::Plan>,
}

impl MotionCheck {
    unsafe fn new(stmt: *mut pg_sys::PlannedStmt) -> Self {
        let mut share_producers = std::collections::HashMap::new();
        for root in plan_roots(stmt) {
            walk_plan_tree(root, &mut |node| {
                if (*node).type_ == pg_sys::NodeTag::T_ShareInputScan && !(*node).lefttree.is_null() {
                    let share_id = (*node.cast::<pg_sys::ShareInputScan>()).share_id;
                    share_producers.insert(share_id, node);
                }
            });
        }
        Self { stmt, share_producers }
    }

    /// Have the rows coming out of `plan` passed through a Motion?
    unsafe fn has_motion(&self, plan: *mut pg_sys::Plan) -> bool {
        if plan.is_null() {
            return false;
        }
        match (*plan).type_ {
            pg_sys::NodeTag::T_Motion => true,
            pg_sys::NodeTag::T_ShareInputScan if (*plan).lefttree.is_null() => {
                let share_id = (*plan.cast::<pg_sys::ShareInputScan>()).share_id;
                self.share_producers
                    .get(&share_id)
                    .is_some_and(|&producer| self.has_motion(producer))
            }
            _ => plan_children(plan).into_iter().any(|child| self.has_motion(child)),
        }
    }

    unsafe fn subplan_root(&self, subplan: *mut pg_sys::SubPlan) -> *mut pg_sys::Plan {
        PgList::<pg_sys::Plan>::from_pg((*self.stmt).subplans)
            .get_ptr((*subplan).plan_id as usize - 1)
            .unwrap_or(std::ptr::null_mut())
    }

    /// Check `plan`, its children and the subplans it runs.  Returns the PARAM_EXEC params used as
    /// `@@@` keys below `plan` that are set further up.
    unsafe fn check_plan(&self, plan: *mut pg_sys::Plan, search_procoid: pg_sys::Oid) -> Vec<i32> {
        if plan.is_null() {
            return Vec::new();
        }

        let mut pending = Vec::new();
        for child in plan_children(plan) {
            pending.extend(self.check_plan(child, search_procoid));
        }

        // InitPlans take no parameters from this query level
        for init_plan in PgList::<pg_sys::SubPlan>::from_pg((*plan).initPlan).iter_ptr() {
            self.check_plan(self.subplan_root(init_plan), search_procoid);
        }

        for key in self.search_keys(plan, search_procoid) {
            match key {
                SearchKey::Expr(expr) => self.check_key(plan, expr),
                SearchKey::Param(paramid) => pending.push(paramid),
            }
        }

        // A NestLoop passes values from its outer row down to the inner side
        if (*plan).type_ == pg_sys::NodeTag::T_NestLoop {
            let nest_loop = plan.cast::<pg_sys::NestLoop>();
            for param in PgList::<pg_sys::NestLoopParam>::from_pg((*nest_loop).nestParams).iter_ptr() {
                if pending.contains(&(*param).paramno) {
                    pending.retain(|&paramid| paramid != (*param).paramno);
                    self.check_key(plan, (*param).paramval.cast());
                }
            }
        }

        pending
    }

    /// Error out if the row supplying the `@@@` key `expr`, evaluated by `plan`, has been moved.
    unsafe fn check_key(&self, plan: *mut pg_sys::Plan, mut expr: *mut pg_sys::Node) {
        while let Some(relabel) = nodecast!(RelabelType, T_RelabelType, expr) {
            expr = (*relabel).arg.cast();
        }

        // Above the scan level, a key column refers to the output of the outer or inner child.
        // Otherwise (a scan, or a key we can't attribute) any child may have supplied the row.
        let moved = match nodecast!(Var, T_Var, expr).map(|var| (*var).varno as u32) {
            Some(pg_sys::OUTER_VAR) => self.has_motion((*plan).lefttree),
            Some(pg_sys::INNER_VAR) => self.has_motion((*plan).righttree),
            _ => plan_children(plan).into_iter().any(|child| self.has_motion(child)),
        };
        if moved {
            ErrorReport::new(
                PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
                "ParadeDB search queries are not supported in distributed environments with data redistribution motion nodes",
                function_name!(),
            )
            .set_detail("a `@@@` condition would be evaluated on rows that a Motion has moved away from the segment holding their index entries")
            .set_hint("make each `@@@` condition filter its own table, e.g. avoid ORing conditions on different tables")
            .report(PgLogLevel::ERROR);
        }
    }

    /// The keys of every `@@@` that `plan` evaluates itself, including those inside the SubPlans
    /// it runs whose key is one of the SubPlan's arguments.
    unsafe fn search_keys(&self, plan: *mut pg_sys::Plan, search_procoid: pg_sys::Oid) -> Vec<SearchKey> {
        struct Data<'a> {
            check: &'a MotionCheck,
            search_procoid: pg_sys::Oid,
            keys: Vec<SearchKey>,
        }

        #[pg_guard]
        unsafe extern "C-unwind" fn walker(
            node: *mut pg_sys::Node,
            data: *mut core::ffi::c_void,
        ) -> bool {
            if node.is_null() {
                return false;
            }

            let data = &mut *data.cast::<Data>();
            let call = if let Some(opexpr) = nodecast!(OpExpr, T_OpExpr, node) {
                Some(((*opexpr).opfuncid, (*opexpr).args))
            } else {
                nodecast!(FuncExpr, T_FuncExpr, node).map(|funcexpr| ((*funcexpr).funcid, (*funcexpr).args))
            };
            if let Some((funcid, args)) = call {
                let args = PgList::<pg_sys::Node>::from_pg(args);
                if funcid == data.search_procoid && !matches_everything(args.get_ptr(1)) {
                    if let Some(arg) = args.get_ptr(0) {
                        data.keys.push(match nodecast!(Param, T_Param, arg) {
                            Some(param) if (*param).paramkind == pg_sys::ParamKind::PARAM_EXEC => {
                                SearchKey::Param((*param).paramid)
                            }
                            _ => SearchKey::Expr(arg),
                        });
                    }
                }
            } else if let Some(subplan) = nodecast!(SubPlan, T_SubPlan, node) {
                // the SubPlan runs here, binding its parameters from this node's row
                let par_params = PgList::<core::ffi::c_void>::from_pg((*subplan).parParam);
                let args = PgList::<pg_sys::Node>::from_pg((*subplan).args);
                let root = data.check.subplan_root(subplan);
                for paramid in data.check.check_plan(root, data.search_procoid) {
                    match par_params.iter_int().position(|par_param| par_param == paramid) {
                        Some(i) => data.keys.extend(args.get_ptr(i).map(SearchKey::Expr)),
                        None => data.keys.push(SearchKey::Param(paramid)),
                    }
                }
            }

            pg_sys::expression_tree_walker(node, Some(walker), (data as *mut Data).cast())
        }

        let mut exprs = vec![(*plan).qual, (*plan).targetlist];
        match (*plan).type_ {
            pg_sys::NodeTag::T_NestLoop | pg_sys::NodeTag::T_MergeJoin | pg_sys::NodeTag::T_HashJoin => {
                exprs.push((*plan.cast::<pg_sys::Join>()).joinqual);
            }
            pg_sys::NodeTag::T_Result => {
                exprs.push((*plan.cast::<pg_sys::Result>()).resconstantqual.cast());
            }
            _ => {}
        }

        let mut data = Data {
            check: self,
            search_procoid,
            keys: Vec::new(),
        };
        for expr in exprs {
            walker(expr.cast(), (&mut data as *mut Data).cast());
        }
        data.keys
    }
}

/// The main plan tree followed by the plans of all SubPlans and InitPlans.
unsafe fn plan_roots(stmt: *mut pg_sys::PlannedStmt) -> Vec<*mut pg_sys::Plan> {
    let mut roots = vec![(*stmt).planTree];
    roots.extend(PgList::<pg_sys::Plan>::from_pg((*stmt).subplans).iter_ptr());
    roots
}

/// `@@@ paradedb.all()` is answered without consulting the index, so it is safe anywhere.
unsafe fn matches_everything(query: Option<*mut pg_sys::Node>) -> bool {
    let Some(query) = query.and_then(|query| nodecast!(Const, T_Const, query)) else {
        return false;
    };
    crate::query::SearchQueryInput::from_datum((*query).constvalue, (*query).constisnull)
        .is_some_and(|query| query.is_all())
}

/// Helper function to traverse plan tree
unsafe fn walk_plan_tree(
    plan_node: *mut pg_sys::Plan,
    visitor: &mut dyn FnMut(*mut pg_sys::Plan)
) {
    if plan_node.is_null() {
        return;
    }

    visitor(plan_node);

    for child in plan_children(plan_node) {
        walk_plan_tree(child, visitor);
    }
}

unsafe fn plan_children(plan_node: *mut pg_sys::Plan) -> Vec<*mut pg_sys::Plan> {
    let mut children = vec![(*plan_node).lefttree, (*plan_node).righttree];

    // Handle child nodes of other plan node types
    let child_list = match (*plan_node).type_ {
        pg_sys::NodeTag::T_Append => (*plan_node.cast::<pg_sys::Append>()).appendplans,
        pg_sys::NodeTag::T_MergeAppend => (*plan_node.cast::<pg_sys::MergeAppend>()).mergeplans,
        pg_sys::NodeTag::T_BitmapAnd => (*plan_node.cast::<pg_sys::BitmapAnd>()).bitmapplans,
        pg_sys::NodeTag::T_BitmapOr => (*plan_node.cast::<pg_sys::BitmapOr>()).bitmapplans,
        pg_sys::NodeTag::T_CustomScan => (*plan_node.cast::<pg_sys::CustomScan>()).custom_plans,
        pg_sys::NodeTag::T_Sequence => (*plan_node.cast::<pg_sys::Sequence>()).subplans,
        pg_sys::NodeTag::T_SubqueryScan => {
            children.push((*plan_node.cast::<pg_sys::SubqueryScan>()).subplan);
            std::ptr::null_mut()
        }
        _ => std::ptr::null_mut(),
    };
    children.extend(PgList::<pg_sys::Plan>::from_pg(child_list).iter_ptr());

    children.retain(|child| !child.is_null());
    children
}

/// Check if motion node checking should be skipped based on EXPLAIN analysis
unsafe fn should_skip_motion_check(parse: *mut pg_sys::Query) -> bool {
    if parse.is_null() {
        return false;
    }

    // Check if this is a utility statement (EXPLAIN is a utility statement)
    let utility_stmt = (*parse).utilityStmt;
    if utility_stmt.is_null() || (*utility_stmt).type_ != pg_sys::NodeTag::T_ExplainStmt {
        return false; // Not an EXPLAIN command, don't skip
    }

    // Cast to ExplainStmt
    let explain_stmt = utility_stmt as *mut pg_sys::ExplainStmt;
    let options = (*explain_stmt).options;

    // Check if ANALYZE option is present
    if !options.is_null() {
        let option_list = PgList::<pg_sys::DefElem>::from_pg(options);
        for option in option_list.iter_ptr() {
            if !option.is_null() {
                let defname = (*option).defname;
                if !defname.is_null() {
                    let option_name = std::ffi::CStr::from_ptr(defname);
                    if let Ok(name_str) = option_name.to_str() {
                        if name_str.eq_ignore_ascii_case("analyze") {
                            return false; // EXPLAIN ANALYZE needs execution, don't skip motion check
                        }
                    }
                }
            }
        }
    }

    // This is EXPLAIN without ANALYZE, skip motion check
    true
}

