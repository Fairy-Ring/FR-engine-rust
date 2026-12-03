use crate::arguments::{
    command_hints, command_parameters, command_returns, is_type_argument, positional_hints,
    proc_hints, stack_hints,
};
use crate::clientscript::{hooks, triggers};
use crate::compiler::Compiler;
use crate::diagnostic_messages as msg;
use crate::diagnostics::{DiagnosticsCollector, Phase};
use crate::parser::*;
use crate::pointer::{PointerSet, PointerType, default_command_pointers};
use crate::sources::Scope;
use crate::symbol::{SymbolKind, SymbolRegistry, SymbolTable};
use crate::types::{BaseVarType, Type};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::slice::from_ref;

const TEST_COMMAND_PREFIXES: &[&str] = &[
    "assert_",
    "test_",
    "setup_",
    "mock_",
    "verify_",
    "wait_for_",
];

const LITERAL_TYPES: &[Type] = &[
    Type::Int,
    Type::Boolean,
    Type::Coord,
    Type::String,
    Type::Char,
    Type::Long,
];

fn is_literal_type(t: Type) -> bool {
    LITERAL_TYPES.contains(&t)
}

/// Whether an int literal is a value of `ty`, not an id to write by name.
/// A colour or a region coord is a value.
pub(crate) fn is_value_type(ty: Type) -> bool {
    is_literal_type(ty)
        || matches!(
            ty,
            Type::Error
                | Type::Any
                | Type::Colour
                | Type::IntBool
                | Type::ClanForumQfc
                | Type::IntArray
                | Type::RegionCoord
        )
}

/// An int literal written where a `ty` belongs: everything named is written by name.
pub(crate) fn raw_id_error(value: i32, ty: Type) -> Option<String> {
    if is_value_type(ty) {
        return None;
    }
    Some(if value == -1 {
        msg::fmt(msg::RAW_NULL_ID, &[ty.name()])
    } else {
        msg::fmt(msg::RAW_ID, &[&value.to_string(), ty.name()])
    })
}

pub struct TypeChecker<'a> {
    stack_returns: bool,
    pub diagnostics: DiagnosticsCollector,
    pub registry: &'a SymbolRegistry,
    file_path: PathBuf,
    current_script_is_test: bool,
    current_script_is_proc: bool,
    lobby: bool,
}

impl<'a> TypeChecker<'a> {
    pub fn new(registry: &'a SymbolRegistry) -> Self {
        TypeChecker {
            stack_returns: false,
            diagnostics: DiagnosticsCollector::new(),
            registry,
            file_path: PathBuf::new(),
            current_script_is_test: false,
            current_script_is_proc: false,
            lobby: false,
        }
    }

    pub fn check_file(&mut self, file: &ScriptFile, file_path: &Path) {
        self.check_file_with_test_boundary(file, file_path, None);
    }

    pub fn check_file_with_test_boundary(
        &mut self,
        file: &ScriptFile,
        file_path: &Path,
        testscript_line: Option<usize>,
    ) {
        self.file_path = file_path.to_path_buf();
        self.lobby = self.registry.visibility.scope(file_path) == Some(Scope::Lobby);
        for script in &file.scripts {
            self.current_script_is_test = match testscript_line {
                Some(ts_line) => script.line >= ts_line,
                None => false,
            };
            self.check_script(script);
        }
    }

    /// A dot form, or a command that needs `.active_player`.
    fn secondary_pointer(&self, expr: &Expr) -> Option<String> {
        let name = match expr {
            Expr::GameVar(name, _) => {
                return name.strip_prefix('.').map(|name| format!(".%{name}"));
            }
            Expr::CommandCall { name, .. } => name,
            Expr::Identifier(name)
                if self
                    .registry
                    .lookup_command(name.trim_start_matches('.'))
                    .is_some() =>
            {
                name
            }
            _ => return None,
        };
        let pointers = match &self.registry.profile {
            Some(profile) => profile.command_pointers.get(name.as_str()),
            None => default_command_pointers().get(name.as_str()),
        };
        let secondary = |set: PointerSet| {
            set.contains(PointerType::ActivePlayer2) || set.contains(PointerType::PActivePlayer2)
        };
        (name.starts_with('.')
            || pointers.is_some_and(|holder| secondary(holder.required) || secondary(holder.set)))
        .then(|| name.clone())
    }

    fn is_test_command(name: &str) -> bool {
        TEST_COMMAND_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    }

    fn check_script(&mut self, script: &ScriptDeclaration) {
        self.current_script_is_proc = script.trigger == "proc";
        if let Some(message) =
            self.registry
                .visibility
                .declaration(&self.file_path, &script.trigger, &script.name)
        {
            self.error(script.line, message);
        }
        self.stack_returns = self
            .registry
            .stack_scripts
            .contains(&format!("{}:{}", script.trigger, script.name));
        let mut locals = SymbolTable::new();

        // Check for duplicate parameter names and invalid parameter types
        let mut seen_params = std::collections::HashSet::new();
        for param in &script.params {
            if !seen_params.insert(param.name.clone()) {
                self.error(
                    script.line,
                    msg::fmt(msg::SCRIPT_LOCAL_REDECLARATION, &[&param.name]),
                );
            }
            // LOCAL_PARAMETER_INVALID_TYPE: certain types can't be used as parameters
            if !Self::type_allows_parameter(param.param_type) {
                self.error(
                    script.line,
                    msg::fmt(
                        msg::LOCAL_PARAMETER_INVALID_TYPE,
                        &[param.param_type.name()],
                    ),
                );
            }
            locals.define_param(param.name.clone(), param.param_type);
        }

        // Validate trigger constraints
        self.check_trigger_constraints(script);
        if !script.name.starts_with('_')
            && let Some(ty) = self
                .registry
                .trigger(&script.trigger)
                .and_then(|trigger| trigger.subject_type)
            && let Some(message) = self.registry.visibility.reference(
                &self.file_path,
                &script
                    .name
                    .parse::<i32>()
                    .map(Expr::IntLiteral)
                    .unwrap_or_else(|_| Expr::Identifier(script.name.clone())),
                Some(if script.name.contains(':') {
                    Type::Component
                } else {
                    ty
                }),
                self.registry,
            )
        {
            self.error(script.line, message);
        }

        for stmt in &script.body {
            self.check_statement(stmt, &mut locals, Some(&script.return_types));
        }
    }

    // ──────────────────── Trigger validation ────────────────────
    // Matching TS ScriptRegistration: checkScriptParameters, checkScriptReturns,
    // checkScriptSubject

    fn check_trigger_constraints(&mut self, script: &ScriptDeclaration) {
        let trigger = script.trigger.as_str();

        if self.stack_returns
            && let Some(info) = triggers::lookup(trigger)
        {
            if info.params.is_some() && !script.return_types.is_empty() {
                self.error(
                    script.line,
                    msg::fmt(msg::SCRIPT_TRIGGER_NO_RETURNS, &[trigger]),
                );
            }
            if let Some((subject, ty)) = info.subject(&script.name) {
                if self.registry.lookup_reference(subject, ty).is_none() {
                    self.error(
                        script.line,
                        format!("Unknown {} trigger subject '{subject}'", ty.name()),
                    );
                } else if let Some(message) = self.registry.visibility.reference(
                    &self.file_path,
                    &Expr::Identifier(subject.to_owned()),
                    Some(ty),
                    self.registry,
                ) {
                    self.error(script.line, message);
                }
            }
        }

        // Triggers that don't allow parameters.
        // Most AP/OP/event triggers don't allow parameters (default in TS).
        // PROC, LABEL, DEBUGPROC, QUEUE, SOFTTIMER, TIMER all allow parameters.
        match trigger {
            "walktrigger" | "login" | "logout" if !script.params.is_empty() => {
                self.error(
                    script.line,
                    msg::fmt(msg::SCRIPT_TRIGGER_NO_PARAMETERS, &[trigger]),
                );
            }
            _ => {}
        }

        // Triggers with required parameter types
        if let Some(expected_params) = self.trigger_expected_params(trigger) {
            let actual: Vec<&str> = script.params.iter().map(|p| p.param_type.name()).collect();
            let expected: Vec<&str> = expected_params.iter().map(|t| t.name()).collect();
            if actual != expected {
                self.error(
                    script.line,
                    msg::fmt(
                        msg::SCRIPT_TRIGGER_EXPECTED_PARAMETERS,
                        &[trigger, &expected.join(", ")],
                    ),
                );
            }
        }

        // Triggers that don't allow return values (TS: allowReturns=false default).
        // Only PROC and LOGOUT have allowReturns=true.
        match trigger {
            "debugproc" | "label" | "queue" | "softtimer" | "timer" | "walktrigger" | "login"
            | "controller_queue" | "npc_queue"
                if !script.return_types.is_empty() =>
            {
                self.error(
                    script.line,
                    msg::fmt(msg::SCRIPT_TRIGGER_NO_RETURNS, &[trigger]),
                );
            }
            _ => {}
        }

        // Triggers with required return types
        if let Some(expected_returns) = self.trigger_expected_returns(trigger)
            && script.return_types != expected_returns
            && !expected_returns.is_empty()
        {
            let expected: Vec<&str> = expected_returns.iter().map(|t| t.name()).collect();
            self.error(
                script.line,
                msg::fmt(
                    msg::SCRIPT_TRIGGER_EXPECTED_RETURNS,
                    &[trigger, &expected.join(", ")],
                ),
            );
        }

        // Subject validation
        let subject = &script.name;
        match trigger {
            // Global-only triggers: subject must be the script name (no entity reference)
            "debugproc" | "command" => {}

            // Triggers that reference entity types — validate subject constraints
            "opnpc1" | "opnpc2" | "opnpc3" | "opnpc4" | "opnpc5" | "opobj1" | "opobj2"
            | "opobj3" | "opobj4" | "opobj5" | "oploc1" | "oploc2" | "oploc3" | "oploc4"
            | "oploc5" | "opplayer1" | "opplayer2" | "opplayer3" | "opplayer4" | "opplayer5"
            | "opnpct" | "opobjt" | "oploct" | "opplayert" | "opnpcu" | "opobju" | "oplocu"
            | "opplayeru" | "ai_opnpc1" | "ai_opnpc2" | "ai_opnpc3" | "ai_opnpc4" | "ai_opnpc5"
            | "ai_oploc1" | "ai_oploc2" | "ai_oploc3" | "ai_oploc4" | "ai_oploc5" | "ai_opobj1"
            | "ai_opobj2" | "ai_opobj3" | "ai_opobj4" | "ai_opobj5" | "ai_opplayer1"
            | "ai_opplayer2" | "ai_opplayer3" | "ai_opplayer4" | "ai_opplayer5" => {
                if subject == "_" {
                    // Global subject is allowed for entity triggers
                } else if subject.starts_with('_') {
                    // Category subject — allowed for entity triggers
                } else if subject.contains(' ') {
                    self.error(
                        script.line,
                        msg::fmt(msg::SCRIPT_SUBJECT_NO_SPACES, &[trigger]),
                    );
                }
            }

            // Triggers that only allow global subjects
            "login" | "logout" | "mapenter" | "mapleave" | "map_enter" | "worldinit"
            | "worldshutdown"
                if subject != "_" && !subject.is_empty() =>
            {
                self.error(
                    script.line,
                    msg::fmt(msg::SCRIPT_SUBJECT_ONLY_GLOBAL, &[trigger]),
                );
            }

            // Proc/label/queue: no spaces, no global-only constraint
            "proc" | "label" | "queue" | "softtimer" | "timer" | "controller_queue"
            | "npc_queue" => {
                if subject.contains(' ') {
                    self.error(
                        script.line,
                        msg::fmt(msg::SCRIPT_SUBJECT_NO_SPACES, &[trigger]),
                    );
                }
                if subject == "_" {
                    self.error(
                        script.line,
                        msg::fmt(msg::SCRIPT_SUBJECT_NO_GLOBAL, &[trigger]),
                    );
                }
                if subject.starts_with('_') && subject.len() > 1 {
                    self.error(
                        script.line,
                        msg::fmt(msg::SCRIPT_SUBJECT_NO_CATEGORY, &[trigger]),
                    );
                }
            }

            _ => {}
        }

        // SCRIPT_COMMAND_ONLY: '*' suffix is only for command triggers
        if script.name.ends_with('*') && trigger != "command" {
            self.error(script.line, msg::SCRIPT_COMMAND_ONLY.to_string());
        }
    }

    fn trigger_expected_params(&self, trigger: &str) -> Option<&'static [Type]> {
        if self.stack_returns {
            triggers::lookup(trigger).and_then(|trigger| trigger.params)
        } else {
            None
        }
    }

    fn trigger_expected_returns(&self, _trigger: &str) -> Option<Vec<Type>> {
        None
    }

    fn type_allows_declaration(t: Type) -> bool {
        !matches!(t, Type::Void | Type::Error | Type::Any)
    }

    fn type_allows_array(t: Type) -> bool {
        Self::type_allows_declaration(t) && t.base_type() == BaseVarType::Integer
    }

    fn type_allows_parameter(t: Type) -> bool {
        !matches!(t, Type::Void | Type::Error)
    }

    fn check_block(
        &mut self,
        stmts: &[Statement],
        parent: &SymbolTable,
        return_types: Option<&[Type]>,
    ) {
        let mut child = parent.new_child();
        for s in stmts {
            self.check_statement(s, &mut child, return_types);
        }
    }

    fn check_statement(
        &mut self,
        stmt: &Statement,
        locals: &mut SymbolTable,
        return_types: Option<&[Type]>,
    ) {
        match stmt {
            Statement::VarDeclaration {
                var_type,
                name,
                value,
                line,
            } => {
                // SCRIPT_LOCAL_REDECLARATION
                if locals.lookup(name).is_some() {
                    self.error(*line, msg::fmt(msg::SCRIPT_LOCAL_REDECLARATION, &[name]));
                }
                // LOCAL_DECLARATION_INVALID_TYPE
                if !Self::type_allows_declaration(*var_type) {
                    self.error(
                        *line,
                        msg::fmt(msg::LOCAL_DECLARATION_INVALID_TYPE, &[var_type.name()]),
                    );
                }

                // A client script's local already holds its default: its value can read it.
                if self.stack_returns {
                    locals.define_local(name.clone(), *var_type, false);
                }
                if let Some(init_expr) = value {
                    self.warn_if_bare_command_value(init_expr, *line);
                    let expr_type = self.infer_expr_type(init_expr, locals, *line, Some(*var_type));
                    if let Some(et) = expr_type
                        && !self.types_compatible(et, *var_type)
                    {
                        self.emit_type_mismatch(*line, et, *var_type);
                    }
                    self.warn_if_int_for_boolean(init_expr, *var_type, *line);
                }
                locals.define_local(name.clone(), *var_type, false);
            }

            Statement::ArrayDeclaration {
                element_type,
                name,
                size,
                line,
            } => {
                // SCRIPT_LOCAL_REDECLARATION
                if locals.lookup(name).is_some_and(|symbol| {
                    !matches!(symbol.kind, SymbolKind::LocalVar { is_array: true, .. })
                }) {
                    self.error(*line, msg::fmt(msg::SCRIPT_LOCAL_REDECLARATION, &[name]));
                }
                // LOCAL_DECLARATION_INVALID_TYPE + LOCAL_ARRAY_INVALID_TYPE
                if !Self::type_allows_declaration(*element_type) {
                    self.error(
                        *line,
                        msg::fmt(msg::LOCAL_DECLARATION_INVALID_TYPE, &[element_type.name()]),
                    );
                }
                if !Self::type_allows_array(*element_type) {
                    self.error(
                        *line,
                        msg::fmt(msg::LOCAL_ARRAY_INVALID_TYPE, &[element_type.name()]),
                    );
                }

                let size_type = self.infer_expr_type(size, locals, *line, Some(Type::Int));
                if let Some(st) = size_type
                    && !self.types_compatible(st, Type::Int)
                {
                    self.emit_type_mismatch(*line, st, Type::Int);
                }
                locals.define_local(name.clone(), *element_type, true);
            }

            Statement::Assignment {
                target,
                value,
                line,
            } => {
                self.warn_if_bare_command_value(value, *line);
                if matches!(target, Expr::MultiAssign(..)) || matches!(value, Expr::Tuple(_)) {
                    let targets = match target {
                        Expr::MultiAssign(targets, _) => targets.as_slice(),
                        _ => from_ref(target),
                    };
                    let values = match value {
                        Expr::Tuple(values) => values.as_slice(),
                        _ => from_ref(value),
                    };
                    let expected: Vec<_> = targets
                        .iter()
                        .filter_map(|target| self.infer_expr_type(target, locals, *line, None))
                        .collect();
                    let hints = stack_hints(self.registry, &expected, values, locals);
                    let actual: Vec<_> = values
                        .iter()
                        .zip(hints)
                        .map(|(value, hint)| self.infer_expr_type(value, locals, *line, hint))
                        .collect();
                    let actual = self.expand_call_types(values, &actual);
                    if actual
                        .iter()
                        .any(|ty| ty.is_none() || *ty == Some(Type::Any))
                    {
                        return;
                    }
                    for base in [BaseVarType::Integer, BaseVarType::String, BaseVarType::Long] {
                        let expected: Vec<_> = expected
                            .iter()
                            .copied()
                            .filter(|ty| ty.base_type() == base)
                            .collect();
                        let actual: Vec<_> = actual
                            .iter()
                            .filter_map(|ty| *ty)
                            .filter(|ty| ty.base_type() == base)
                            .collect();
                        if expected.len() != actual.len() {
                            self.error(
                                *line,
                                "Assignment value count does not match its targets".into(),
                            );
                        }
                        for (actual, expected) in actual.into_iter().zip(expected) {
                            if !self.types_compatible(actual, expected) {
                                self.emit_type_mismatch(*line, actual, expected);
                            }
                        }
                    }
                    return;
                }
                let target_type = self.infer_expr_type(target, locals, *line, None);
                let value_type = self.infer_expr_type(value, locals, *line, target_type);
                if let (Some(tt), Some(vt)) = (target_type, value_type)
                    && !self.types_compatible(vt, tt)
                {
                    self.emit_type_mismatch(*line, vt, tt);
                }
                if let Some(tt) = target_type {
                    self.warn_if_int_for_boolean(value, tt, *line);
                }
            }

            Statement::If {
                condition,
                body,
                else_if,
                else_body,
                line,
                ..
            } => {
                self.check_condition(condition, locals, *line);
                self.check_block(body, locals, return_types);
                for (cond, stmts, ei_line) in else_if {
                    self.check_condition(cond, locals, *ei_line);
                    self.check_block(stmts, locals, return_types);
                }
                if let Some(else_stmts) = else_body {
                    self.check_block(else_stmts, locals, return_types);
                }
            }

            Statement::While {
                condition,
                body,
                line,
            } => {
                self.check_condition(condition, locals, *line);
                self.check_block(body, locals, return_types);
            }

            Statement::Switch {
                switch_type,
                expr,
                cases,
                default,
                line,
                ..
            } => {
                let type_name = switch_type.strip_prefix("switch_").unwrap_or(switch_type);
                let resolved_type = Type::from_name(type_name);
                if resolved_type.is_none() {
                    self.error(*line, msg::fmt(msg::GENERIC_INVALID_TYPE, &[type_name]));
                }
                let switch_ty = resolved_type.unwrap_or(Type::Error);

                // SWITCH_INVALID_TYPE: check if the type supports switch
                if switch_ty != Type::Error && !switch_ty.allow_switch() {
                    self.error(
                        *line,
                        msg::fmt(msg::SWITCH_INVALID_TYPE, &[switch_ty.name()]),
                    );
                }

                let expr_type = self.infer_expr_type(expr, locals, *line, Some(switch_ty));
                let valid_expr = switch_ty != Type::Error
                    && switch_ty.allow_switch()
                    && expr_type.is_some_and(|actual| {
                        actual != Type::Error && self.types_compatible(actual, switch_ty)
                    });
                if let Some(et) = expr_type
                    && switch_ty != Type::Error
                    && !self.types_compatible(et, switch_ty)
                {
                    self.emit_type_mismatch(*line, et, switch_ty);
                }

                // SWITCH_DUPLICATE_DEFAULT: the parser only stores one default block,
                // so duplicate default detection happens at parse time.

                for case in cases {
                    self.check_switch_case(case, Some(switch_ty), locals, return_types, *line);
                }
                if let Some(default_stmts) = default {
                    self.check_block(default_stmts, locals, return_types);
                } else if valid_expr {
                    let domain = if self.registry.switch_values(switch_ty).is_some() {
                        switch_ty
                    } else if switch_ty == Type::Int {
                        expr_type.unwrap_or(switch_ty)
                    } else {
                        switch_ty
                    };
                    self.check_exhaustive_switch(domain, switch_ty, cases, *line);
                }
            }

            Statement::Return { values, line } => {
                let script_returns = match return_types {
                    Some(rt) => rt,
                    None => {
                        self.error(*line, msg::RETURN_ORPHAN.to_string());
                        return;
                    }
                };
                if self.stack_returns {
                    let hints = positional_hints(self.registry, script_returns, values, locals);
                    let actual: Vec<_> = values
                        .iter()
                        .zip(hints)
                        .map(|(value, hint)| self.infer_expr_type(value, locals, *line, hint))
                        .collect();
                    self.check_call_arguments(
                        "return",
                        script_returns,
                        &actual,
                        values,
                        *line,
                        CallKind::Proc,
                    );
                    return;
                }
                let is_single_proc_call = values.len() == 1
                    && matches!(&values[0], Expr::ProcCall { .. } | Expr::CommandCall { .. });
                if values.len() != script_returns.len() && !is_single_proc_call {
                    self.error(
                        *line,
                        msg::fmt(
                            msg::GENERIC_TYPE_MISMATCH,
                            &[
                                &format!("{} value(s)", values.len()),
                                &format!("{} value(s)", script_returns.len()),
                            ],
                        ),
                    );
                }
                for (i, val) in values.iter().enumerate() {
                    let hint = script_returns.get(i).copied();
                    let val_type = self.infer_expr_type(val, locals, *line, hint);
                    if let Some(vt) = val_type
                        && let Some(expected) = hint
                        && !self.types_compatible(vt, expected)
                    {
                        self.emit_type_mismatch(*line, vt, expected);
                    }
                    if let Some(expected) = hint {
                        self.warn_if_int_for_boolean(val, expected, *line);
                    }
                }
            }

            Statement::Expression { expr, line } => {
                // A bare command reference used as a statement (e.g. `mes;`)
                // compiles to its opcode and is discarded — flag it specifically.
                let bare_cmd = self.warn_if_bare_command_value(expr, *line);
                let expr_type = self.infer_expr_type(expr, locals, *line, None);
                if !bare_cmd
                    && let Some(et) = expr_type
                    && et != Type::Error
                    && !self.expression_has_side_effects(expr)
                {
                    self.warning(*line, msg::EXPRESSION_STATEMENT_NO_SIDE_EFFECT.to_string());
                }
            }
            Statement::OrphanCase { case, line } => {
                self.check_switch_case(case, None, locals, return_types, *line);
            }
            Statement::Empty => {}
        }
    }

    fn check_condition(&mut self, expr: &Expr, locals: &SymbolTable, line: usize) {
        match expr {
            Expr::BinaryOp { op, lhs, rhs } => {
                // CONDITION_NOT_VALID: non-logical operators can't have condition
                // sub-expressions (e.g. `if (($a < $b) = ($c < $d))` is invalid)
                match op {
                    BinOp::Eq
                    | BinOp::NotEq
                    | BinOp::Lt
                    | BinOp::Gt
                    | BinOp::LtEq
                    | BinOp::GtEq
                        if (self.is_condition_expr(lhs) || self.is_condition_expr(rhs)) =>
                    {
                        self.error(line, msg::CONDITION_NOT_VALID.to_string());
                        return;
                    }
                    _ => {}
                }

                let lt = self.infer_expr_type(lhs, locals, line, None);
                let rhs_hint = lt;
                let rt = self.infer_expr_type(rhs, locals, line, rhs_hint);

                match op {
                    BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq => {
                        if let Some(ref lt) = lt
                            && lt.base_type() == BaseVarType::String
                            && *lt != Type::Error
                            && *lt != Type::Any
                        {
                            self.error(line, msg::fmt(msg::ARITHMETIC_INVALID_TYPE, &[lt.name()]));
                        }
                        if let Some(ref rt) = rt
                            && rt.base_type() == BaseVarType::String
                            && *rt != Type::Error
                            && *rt != Type::Any
                        {
                            self.error(line, msg::fmt(msg::ARITHMETIC_INVALID_TYPE, &[rt.name()]));
                        }
                    }
                    BinOp::Eq | BinOp::NotEq => {
                        if let (Some(lt), Some(rt)) = (&lt, &rt)
                            && *lt == Type::String
                            && *rt == Type::String
                        {
                            let op_str = if *op == BinOp::Eq { "=" } else { "!" };
                            self.error(
                                line,
                                msg::fmt(msg::BINOP_INVALID_TYPES, &[op_str, lt.name(), rt.name()]),
                            );
                        }
                        if let Some(lt) = lt {
                            self.warn_if_int_for_boolean(rhs, lt, line);
                        }
                        if let Some(rt) = rt {
                            self.warn_if_int_for_boolean(lhs, rt, line);
                        }
                    }
                    _ => {}
                }
            }
            Expr::LogicalOp { lhs, rhs, .. } => {
                self.check_condition(lhs, locals, line);
                self.check_condition(rhs, locals, line);
            }
            _ => {
                if let Some(ty) = self.infer_expr_type(expr, locals, line, None)
                    && ty.base_type() != BaseVarType::Integer
                {
                    self.error(
                        line,
                        format!("Condition requires a boolean or integer, got {}", ty.name()),
                    );
                }
            }
        }
    }

    fn is_condition_expr(&self, expr: &Expr) -> bool {
        match expr {
            Expr::BinaryOp { op, .. } => matches!(
                op,
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq
            ),
            Expr::LogicalOp { .. } => true,
            _ => false,
        }
    }

    fn check_exhaustive_switch(
        &mut self,
        ty: Type,
        case_type: Type,
        cases: &[SwitchCase],
        line: usize,
    ) {
        let Some(domain) = self.registry.switch_values(ty) else {
            return;
        };
        let mut covered = HashSet::new();
        for value in cases.iter().flat_map(|case| &case.values) {
            let value = match value {
                Expr::IntLiteral(value) | Expr::CoordLiteral(value) => Some(*value),
                Expr::BoolLiteral(value) => Some(i32::from(*value)),
                Expr::NullLiteral => Some(-1),
                Expr::ConstantVar(name, _) => {
                    self.registry
                        .lookup_constant(name)
                        .and_then(|symbol| match symbol.kind {
                            SymbolKind::Constant { int_value, .. } => int_value,
                            _ => None,
                        })
                }
                // Use the source switch's case hint, just as code generation does.
                // The tested expression may supply a narrower closed domain.
                Expr::StringLiteral(name) => self.registry.lookup_reference(name, case_type),
                Expr::Identifier(name) => name
                    .split_once(':')
                    .and_then(|(interface, component)| {
                        self.registry.lookup_component(interface, component)
                    })
                    .or_else(|| self.registry.lookup_reference(name, case_type))
                    .or_else(|| {
                        self.registry
                            .entity_ids
                            .get(name)
                            .and_then(|entry| entry.primary)
                            .map(|entity| entity.id)
                    })
                    .or_else(|| {
                        self.registry
                            .lookup_constant(name)
                            .and_then(|symbol| match symbol.kind {
                                SymbolKind::Constant { int_value, .. } => int_value,
                                _ => None,
                            })
                    }),
                Expr::BinaryOp {
                    op: BinOp::Add,
                    lhs,
                    rhs,
                } => match (lhs.as_ref(), rhs.as_ref()) {
                    (Expr::Identifier(left), Expr::Identifier(right)) => self
                        .registry
                        .lookup_entity_id_typed(&format!("{left}+{right}"), case_type),
                    _ => None,
                },
                _ => None,
            };
            let Some(value) = value else {
                return;
            };
            covered.insert(value);
        }
        let missing = domain
            .iter()
            .filter(|(value, _)| !covered.contains(*value))
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            let listed = missing
                .iter()
                .take(12)
                .copied()
                .collect::<Vec<_>>()
                .join(", ");
            let more = if missing.len() > 12 {
                format!(" and {} more", missing.len() - 12)
            } else {
                String::new()
            };
            self.warning(line, format!("Non-exhaustive switch on {}: missing {listed}{more}; add the cases or a default branch.", ty.name()));
        }
    }

    /// Mirrors TS `visitSwitchCase`: type-checks a single switch case entry.
    /// `parent_switch_type` is `Some` when the case is inside a switch statement,
    /// `None` if the case was somehow orphaned (CASE_WITHOUT_SWITCH).
    fn check_switch_case(
        &mut self,
        case: &SwitchCase,
        parent_switch_type: Option<Type>,
        locals: &SymbolTable,
        return_types: Option<&[Type]>,
        line: usize,
    ) {
        let switch_ty = match parent_switch_type {
            Some(t) => t,
            None => {
                self.error(line, msg::CASE_WITHOUT_SWITCH.to_string());
                return;
            }
        };

        for val in &case.values {
            if !self.is_constant_expression(val) {
                self.warning(line, msg::SWITCH_CASE_NOT_CONSTANT.to_string());
            }
            let val_type = self.infer_expr_type(val, locals, line, Some(switch_ty));
            if let Some(vt) = val_type
                && switch_ty != Type::Error
                && !self.types_compatible(vt, switch_ty)
            {
                self.emit_type_mismatch(line, vt, switch_ty);
            }
        }
        self.check_block(&case.body, locals, return_types);
    }

    /// Infer the type of an expression with an optional type hint.
    /// The hint flows top-down from context (command params, variable type, etc.)
    /// and is used for context-aware identifier/literal resolution — the same
    /// approach codegen uses via `compile_expr_hinted`.
    fn infer_expr_type(
        &mut self,
        expr: &Expr,
        locals: &SymbolTable,
        line: usize,
        hint: Option<Type>,
    ) -> Option<Type> {
        if let Some(message) =
            self.registry
                .visibility
                .reference(&self.file_path, expr, hint, self.registry)
        {
            self.error(line, message);
            return Some(Type::Error);
        }
        if self.lobby
            && let Some(form) = self.secondary_pointer(expr)
        {
            let at = match expr {
                Expr::GameVar(_, at) | Expr::CommandCall { call_line: at, .. } if *at > 0 => *at,
                _ => line,
            };
            self.error(at, msg::fmt(msg::LOBBY_SECONDARY_POINTER, &[&form]));
        }
        match expr {
            Expr::IntLiteral(value) => {
                if let Some(h) = hint {
                    if let Some(message) = raw_id_error(*value, h) {
                        self.error(line, message);
                        return Some(h);
                    }
                    if h == Type::Boolean {
                        return Some(Type::Boolean);
                    }
                }
                Some(Type::Int)
            }
            Expr::LongLiteral(_) => Some(Type::Long),
            Expr::StringLiteral(s) => {
                // Matching TS visitStringLiteral: if hint is a non-literal type,
                // the string is treated as a symbol reference (e.g. "sailing journey"
                // with hint=midi resolves to a midi entity).
                if let Some(h) = hint
                    && !is_literal_type(h)
                    && h != Type::Error
                    && h != Type::Any
                {
                    // Verify the name resolves against the registry.
                    // If it doesn't, surface a warning so silent
                    // fallthrough to `push_string` at codegen doesn't
                    // produce a runtime bug.
                    //
                    // Mirror the identifier-path resolution cascade:
                    //   1. typed entity table (strict)
                    //   2. untyped entity table (subtype tolerance,
                    //      e.g. obj ⊂ namedobj)
                    //   3. proc/script registries (for proc/label/
                    //      queue/timer/walktrigger hints)
                    let typed_ok = self.registry.lookup_reference(s, h).is_some();
                    let untyped_ok = self.registry.lookup_entity_id(s).is_some();
                    let script_ok = self.registry.proc_script_id(s).is_some()
                        || self.registry.script_id(s).is_some();
                    if !typed_ok && !untyped_ok && !script_ok {
                        self.emit_unresolved_entity_warning(line, s, h);
                    } else if is_valid_bare_ident(s) {
                        // The string literal resolves AND its name is a
                        // legal bare identifier — recommend the bare form
                        // for clarity.
                        self.emit_prefer_bare_ident_warning(line, s, h);
                    }
                    return Some(h);
                }
                Some(Type::String)
            }
            Expr::BoolLiteral(_) => Some(Type::Boolean),
            Expr::NullLiteral => {
                // Matching TS visitNullLiteral: use hint if provided
                if let Some(h) = hint
                    && h != Type::Error
                {
                    return Some(h);
                }
                Some(Type::Int)
            }
            Expr::CharLiteral(_) => Some(Type::Char),
            Expr::CoordLiteral(_) => Some(Type::Coord),

            Expr::LocalVar(name, src_line) => {
                if let Some(sym) = locals.lookup(name) {
                    match &sym.kind {
                        SymbolKind::LocalVar {
                            var_type, is_array, ..
                        } => {
                            // LOCAL_ARRAY_REFERENCE_NOINDEX: array var used without index
                            if *is_array {
                                self.error(
                                    *src_line,
                                    msg::fmt(msg::LOCAL_ARRAY_REFERENCE_NOINDEX, &[name]),
                                );
                                return Some(Type::Error);
                            }
                            Some(*var_type)
                        }
                        SymbolKind::ScriptParam { param_type, .. } => Some(*param_type),
                        _ => None,
                    }
                } else {
                    self.error(
                        *src_line,
                        msg::fmt(msg::LOCAL_REFERENCE_UNRESOLVED, &[name]),
                    );
                    Some(Type::Error)
                }
            }

            Expr::ArrayAccess { name, index } => {
                if let Some(sym) = locals.lookup(name) {
                    match &sym.kind {
                        SymbolKind::LocalVar {
                            var_type, is_array, ..
                        } => {
                            if !is_array {
                                // LOCAL_REFERENCE_NOT_ARRAY: indexing a non-array
                                self.error(line, msg::fmt(msg::LOCAL_REFERENCE_NOT_ARRAY, &[name]));
                            }
                            let idx_type =
                                self.infer_expr_type(index, locals, line, Some(Type::Int));
                            if let Some(it) = idx_type
                                && !self.types_compatible(it, Type::Int)
                            {
                                self.emit_type_mismatch(line, it, Type::Int);
                            }
                            Some(*var_type)
                        }
                        SymbolKind::ScriptParam { param_type, .. } => {
                            self.error(line, msg::fmt(msg::LOCAL_REFERENCE_NOT_ARRAY, &[name]));
                            Some(*param_type)
                        }
                        _ => None,
                    }
                } else {
                    self.error(line, msg::fmt(msg::LOCAL_REFERENCE_UNRESOLVED, &[name]));
                    Some(Type::Error)
                }
            }

            Expr::GameVar(name, src_line) => {
                if let Some(sym) = self.registry.lookup_game_var(name) {
                    match &sym.kind {
                        SymbolKind::GameVar { var_type, .. } => Some(*var_type),
                        _ => None,
                    }
                } else {
                    self.error(*src_line, msg::fmt(msg::GAME_REFERENCE_UNRESOLVED, &[name]));
                    Some(Type::Error)
                }
            }

            Expr::ConstantVar(name, src_line) => {
                if let Some((_, ty, _)) = self.registry.constant_reference(name, hint) {
                    return Some(ty);
                }
                if let Some(sym) = self.registry.lookup_constant(name) {
                    match &sym.kind {
                        SymbolKind::Constant { const_type, .. } => Some(*const_type),
                        _ => None,
                    }
                } else {
                    self.error(
                        *src_line,
                        msg::fmt(msg::CONSTANT_REFERENCE_UNRESOLVED, &[name]),
                    );
                    Some(Type::Error)
                }
            }

            Expr::Identifier(name) => {
                // Type-aware resolution: if hint is provided and there's a typed entity match, use it.
                // This mirrors codegen's compile_expr_hinted (compiler.rs:1079).
                if let Some(h) = hint
                    && h != Type::Error
                    && h != Type::Any
                    && self.registry.lookup_reference(name, h).is_some()
                {
                    return Some(h);
                }

                // When hint is Int, type chars (coord, obj, stat, …) take
                // priority over same-named commands so that e.g.
                // enum(int, coord, …) resolves `coord` as the type-char
                // constant rather than the `coord` command.
                if hint == Some(Type::Int) && self.registry.type_chars.contains_key(name) {
                    return Some(Type::Int);
                }

                // Fallback: constants → entity IDs → commands → type chars.
                // Entity ids are ints, so a string or long slot takes a
                // same-named command (`name`, not a component called name).
                let entity = self.registry.lookup_entity_id(name).filter(|entity| {
                    !self.registry.command_fills(name, hint)
                        && !(entity.const_type == Type::Param
                            && hint != Some(Type::Param)
                            && self.registry.type_chars.contains_key(name))
                });
                if let Some(sym) = self.registry.lookup_constant(name) {
                    match &sym.kind {
                        SymbolKind::Constant { const_type, .. } => Some(*const_type),
                        other => {
                            let kind_name = other.kind_name();
                            self.error(
                                line,
                                msg::fmt(msg::UNSUPPORTED_SYMBOLTYPE_TO_TYPE, &[kind_name]),
                            );
                            Some(Type::Error)
                        }
                    }
                } else if let Some(e) = entity {
                    Some(e.const_type)
                } else if let Some(sym) = self.registry.lookup_command(name).cloned() {
                    if let SymbolKind::Command { return_types, .. } = &sym.kind {
                        return return_types.first().copied();
                    }
                    self.error(
                        line,
                        msg::fmt(msg::UNSUPPORTED_SYMBOLTYPE_TO_TYPE, &[sym.kind.kind_name()]),
                    );
                    Some(Type::Error)
                } else if self.registry.type_chars.contains_key(name) {
                    Some(Type::Int)
                } else if name.contains(':') {
                    // Component reference: "interface:component"
                    let parts: Vec<&str> = name.splitn(2, ':').collect();
                    if parts.len() == 2
                        && self.registry.lookup_component(parts[0], parts[1]).is_some()
                    {
                        Some(Type::Component)
                    } else if let Some(h) = hint {
                        if h != Type::Error {
                            Some(h)
                        } else {
                            Some(Type::Error)
                        }
                    } else {
                        self.error(line, msg::fmt(msg::GENERIC_UNRESOLVED_SYMBOL, &[name]));
                        Some(Type::Error)
                    }
                } else {
                    // Matching TS resolveSymbol:
                    // - If hint is String, treat identifier as string (allowToString)
                    // - If hint exists, trust it (codegen resolves via entity_ids_typed)
                    // - If no hint and no match, emit error
                    if let Some(h) = hint {
                        if h == Type::String {
                            return Some(Type::String);
                        }
                        if h != Type::Error {
                            // Before "trusting the hint", verify the name
                            // actually resolves somewhere. If not, codegen
                            // will silently emit push_int(-1) for unknown
                            // identifiers — surface a warning so the typo is
                            // visible at compile time.
                            //
                            // Resolution sources (matching codegen's cascade
                            // in compile_expr for Ident):
                            //   1. entity_ids_typed (typed entities)
                            //   2. entity_ids (untyped entity fallback)
                            //   3. trigger_table::byte (server trigger names
                            //      like `oploc1`, `apnpc1`)
                            //   4. command_opcode (bare command names used as
                            //      the opcode literal when hint is Int)
                            //   5. proc_script_id / script_id (script refs
                            //      for proc/label/queue/timer/walktrigger
                            //      params)
                            let resolved = self.registry.lookup_entity_id_typed(name, h).is_some()
                                || self.registry.lookup_entity_id(name).is_some()
                                || self
                                    .registry
                                    .trigger(name)
                                    .is_some_and(|trigger| trigger.byte.is_some())
                                || (h == Type::Int && self.registry.command_opcode(name).is_some())
                                || self.registry.proc_script_id(name).is_some()
                                || self.registry.script_id(name).is_some();
                            if !resolved {
                                self.error(line, msg::fmt(msg::GENERIC_UNRESOLVED_SYMBOL, &[name]));
                                return Some(Type::Error);
                            }
                            return Some(h);
                        }
                    }
                    self.error(line, msg::fmt(msg::GENERIC_UNRESOLVED_SYMBOL, &[name]));
                    Some(Type::Error)
                }
            }

            Expr::BinaryOp { op, lhs, rhs } => match op {
                BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::Mod
                | BinOp::BitAnd
                | BinOp::BitOr => {
                    // Entity names may contain `+` (e.g. `cheese+tom_batta`,
                    // `premade_cheese+tom_batta`). The parser represents these
                    // as BinaryOp::Add with two Identifier children. Before
                    // descending (which would fire spurious "unresolved"
                    // warnings on each half), check if the combined name
                    // resolves as a single entity and short-circuit.
                    if matches!(op, BinOp::Add)
                        && let (Expr::Identifier(lname), Expr::Identifier(rname)) =
                            (lhs.as_ref(), rhs.as_ref())
                    {
                        let combined = format!("{}+{}", lname, rname);
                        if let Some(h) = hint {
                            if self.registry.lookup_entity_id_typed(&combined, h).is_some()
                                || self.registry.lookup_entity_id(&combined).is_some()
                            {
                                return Some(h);
                            }
                        } else if let Some(e) = self.registry.lookup_entity_id(&combined) {
                            return Some(e.const_type);
                        }
                    }

                    let expected = hint.unwrap_or(Type::Int);
                    // A number in arithmetic is a number, not an id (`calc($obj + 1)`).
                    let operand =
                        |e: &Expr| (!matches!(e, Expr::IntLiteral(_))).then_some(expected);
                    let lt = self.infer_expr_type(lhs, locals, line, operand(lhs));
                    let rt = self.infer_expr_type(rhs, locals, line, operand(rhs));
                    if let Some(ref lt) = lt
                        && lt.base_type() == BaseVarType::String
                        && *lt != Type::Error
                        && *lt != Type::Any
                    {
                        self.error(line, msg::fmt(msg::ARITHMETIC_INVALID_TYPE, &[lt.name()]));
                    }
                    if let Some(ref rt) = rt
                        && rt.base_type() == BaseVarType::String
                        && *rt != Type::Error
                        && *rt != Type::Any
                    {
                        self.error(line, msg::fmt(msg::ARITHMETIC_INVALID_TYPE, &[rt.name()]));
                    }
                    if matches!(lt, Some(Type::Long)) || matches!(rt, Some(Type::Long)) {
                        Some(Type::Long)
                    } else {
                        Some(hint.unwrap_or(Type::Int))
                    }
                }
                BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq => {
                    let lt = self.infer_expr_type(lhs, locals, line, None);
                    let _ = self.infer_expr_type(rhs, locals, line, lt);
                    Some(Type::Boolean)
                }
            },

            Expr::LogicalOp { lhs, rhs, .. } => {
                let _ = self.infer_expr_type(lhs, locals, line, None);
                let _ = self.infer_expr_type(rhs, locals, line, None);
                Some(Type::Boolean)
            }

            Expr::Calc(inner) => {
                let expected = hint.unwrap_or(Type::Int);
                let inner_type = self.infer_expr_type(inner, locals, line, Some(expected));
                if let Some(ref it) = inner_type
                    && it.base_type() == BaseVarType::String
                    && *it != Type::Error
                    && *it != Type::Any
                {
                    self.error(line, msg::fmt(msg::ARITHMETIC_INVALID_TYPE, &[it.name()]));
                }
                inner_type
            }

            Expr::CommandCall {
                name,
                args,
                call_line,
                ..
            } => {
                let call = match hooks::server_call(self.registry, name, args, locals, *call_line) {
                    Ok(call) => call,
                    Err(error) => {
                        self.error(*call_line, error);
                        return Some(Type::Error);
                    }
                };
                let (name, args, call_line) = match &call {
                    Some(Expr::CommandCall {
                        name,
                        args,
                        call_line,
                        ..
                    }) => (name, args, call_line),
                    _ => (name, args, call_line),
                };
                let lookup_name = name.strip_prefix('.').unwrap_or(name);
                if lookup_name.starts_with("__") {
                    let (values, result): (Vec<&Expr>, Option<Type>) = match lookup_name {
                        "__label" | "__jump" | "__opcode" => (vec![], None),
                        "__branch" => (args.iter().skip(2).collect(), None),
                        "__switch" => (args.first().into_iter().collect(), None),
                        "__push" => (args.iter().collect(), None),
                        "__pop_int" => (vec![], Some(Type::Int)),
                        "__pop_string" => (vec![], Some(Type::String)),
                        "__pop_long" => (vec![], Some(Type::Long)),
                        "__join" => (args.iter().collect(), Some(Type::String)),
                        "__get_array" => (args.iter().collect(), Some(Type::Int)),
                        "__set_array" | "__define_array" => (args.iter().collect(), None),
                        _ => {
                            self.error(*call_line, format!("Unknown intrinsic {name}"));
                            (vec![], None)
                        }
                    };
                    for value in values {
                        self.infer_expr_type(value, locals, *call_line, None);
                    }
                    return result;
                }

                if !self.current_script_is_test
                    && Self::is_test_command(lookup_name)
                    && !self.registry.stack_commands.contains(lookup_name)
                {
                    self.error(
                        *call_line,
                        msg::fmt(msg::TEST_COMMAND_FROM_PRODUCTION, &[lookup_name]),
                    );
                }

                let lowered =
                    match hooks::lower(self.registry, lookup_name, args, locals, *call_line) {
                        Ok(args) => args,
                        Err(error) => {
                            self.error(*call_line, error);
                            return Some(Type::Error);
                        }
                    };
                let args = lowered.as_deref().unwrap_or(args);
                let hints = command_hints(self.registry, lookup_name, args, locals);

                // A runclientscript callback's ids are already resolved: its
                // literals are the ones `hooks::server_call` checked or made.
                let resolved = call.is_some();
                let arg_types: Vec<Option<Type>> = args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        if let Expr::IntLiteral(code) = a
                            && is_type_argument(self.registry, lookup_name, i)
                        {
                            let name = u8::try_from(*code)
                                .ok()
                                .and_then(|code| Type::from_char(code as char))
                                .map_or("its type name", |ty| ty.name());
                            self.error(
                                *call_line,
                                msg::fmt(msg::RAW_TYPE_CODE, &[&code.to_string(), name]),
                            );
                        }
                        let arg_hint = hints.get(i).copied().flatten();
                        let arg_hint =
                            arg_hint.filter(|_| !(resolved && matches!(a, Expr::IntLiteral(_))));
                        self.infer_expr_type(a, locals, *call_line, arg_hint)
                    })
                    .collect();

                let is_variadic = lookup_name.ends_with('*');
                let cmd_sym = self
                    .registry
                    .lookup_command(lookup_name)
                    .cloned()
                    .or_else(|| {
                        lookup_name.strip_suffix('*').and_then(|base| {
                            let vararg_name = format!("{}vararg", base);
                            self.registry.lookup_command(&vararg_name).cloned()
                        })
                    });
                if let Some(sym) = cmd_sym {
                    if let SymbolKind::Command {
                        param_types: cmd_params,
                        ..
                    } = &sym.kind
                    {
                        if self.registry.stack_commands.contains(lookup_name) {
                            if self.registry.hook_commands.contains_key(lookup_name)
                                && !args.iter().any(|arg| matches!(arg, Expr::StringLiteral(_)))
                            {
                                self.error(
                                    *call_line,
                                    "Client hook needs a constant signature".into(),
                                );
                            }
                            let params =
                                command_parameters(self.registry, lookup_name, args, locals);
                            self.check_call_arguments(
                                name,
                                &params,
                                &arg_types,
                                args,
                                *call_line,
                                CallKind::Command,
                            );
                        } else if let Some(fixed) = Compiler::command_variadic_info(lookup_name) {
                            self.check_variadic_arguments(
                                name,
                                lookup_name,
                                fixed,
                                cmd_params,
                                &arg_types,
                                args,
                                *call_line,
                            );
                        } else if !is_variadic {
                            self.check_call_arguments(
                                name,
                                cmd_params,
                                &arg_types,
                                args,
                                *call_line,
                                CallKind::Command,
                            );
                        }
                        return command_returns(self.registry, lookup_name, args)
                            .first()
                            .copied();
                    }
                } else {
                    self.error(
                        *call_line,
                        msg::fmt(msg::COMMAND_REFERENCE_UNRESOLVED, &[name]),
                    );
                    return Some(Type::Error);
                }
                None
            }

            Expr::ProcCall {
                name,
                args,
                call_line,
                ..
            } => {
                // Use trigger-scoped lookup to avoid name collisions
                let script_sym = self
                    .registry
                    .lookup_script_by_trigger("proc", name)
                    .or_else(|| self.registry.lookup_script_by_trigger("clientscript", name))
                    .cloned();

                if self.registry.proc_script_id(name).is_none() && script_sym.is_none() {
                    self.error(
                        *call_line,
                        msg::fmt(msg::PROC_REFERENCE_UNRESOLVED, &[name]),
                    );
                    // Still infer arg types even on error
                    for arg in args {
                        let _ = self.infer_expr_type(arg, locals, *call_line, None);
                    }
                    return Some(Type::Error);
                }

                if !self.current_script_is_test && self.registry.is_test_script("proc", name) {
                    self.error(
                        *call_line,
                        msg::fmt(msg::TEST_PROC_FROM_PRODUCTION, &[name]),
                    );
                }

                let (p_types, r_types) = if let Some(ref sym) = script_sym {
                    if let SymbolKind::Script {
                        param_types,
                        return_types,
                        ..
                    } = &sym.kind
                    {
                        (param_types.clone(), return_types.clone())
                    } else {
                        (vec![], vec![])
                    }
                } else {
                    (vec![], vec![])
                };

                let hints = proc_hints(self.registry, name, args, locals);
                let arg_types: Vec<Option<Type>> = args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let arg_hint = hints.get(i).copied().flatten();
                        self.infer_expr_type(a, locals, *call_line, arg_hint)
                    })
                    .collect();

                if script_sym.is_some() {
                    self.check_call_arguments(
                        name,
                        &p_types,
                        &arg_types,
                        args,
                        *call_line,
                        CallKind::Proc,
                    );
                }
                r_types.first().copied()
            }

            Expr::JumpCall {
                name,
                args,
                call_line,
                ..
            } => {
                if self.current_script_is_proc {
                    self.error(*call_line, msg::fmt(msg::JUMP_IN_PROC, &[name]));
                }
                let script_sym = self
                    .registry
                    .lookup_script_by_trigger("label", name)
                    .cloned();

                if self.registry.label_script_id(name).is_none() {
                    self.error(
                        *call_line,
                        msg::fmt(msg::JUMP_REFERENCE_UNRESOLVED, &[name]),
                    );
                    for arg in args {
                        let _ = self.infer_expr_type(arg, locals, *call_line, None);
                    }
                    return Some(Type::Error);
                }

                if !self.current_script_is_test && self.registry.is_test_script("label", name) {
                    self.error(
                        *call_line,
                        msg::fmt(msg::TEST_LABEL_FROM_PRODUCTION, &[name]),
                    );
                }

                let p_types = if let Some(ref sym) = script_sym {
                    if let SymbolKind::Script { param_types, .. } = &sym.kind {
                        param_types.clone()
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                };

                let arg_types: Vec<Option<Type>> = args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let arg_hint = p_types.get(i).copied();
                        self.infer_expr_type(a, locals, *call_line, arg_hint)
                    })
                    .collect();

                if script_sym.is_some() {
                    self.check_call_arguments(
                        name,
                        &p_types,
                        &arg_types,
                        args,
                        *call_line,
                        CallKind::Jump,
                    );
                }
                None
            }

            Expr::JoinedString { parts } => {
                for part in parts {
                    if let StringPart::Expr(e) = part {
                        let _ = self.infer_expr_type(e, locals, line, Some(Type::String));
                    }
                }
                Some(Type::String)
            }

            Expr::Tuple(values) => {
                for value in values {
                    self.infer_expr_type(value, locals, line, None);
                }
                None
            }
            Expr::MultiAssign(targets, _) => {
                // ASSIGN_MULTI_ARRAY: arrays are not allowed in multi-assignment
                for target in targets {
                    if let Expr::ArrayAccess { name, .. } = target {
                        self.error(line, msg::fmt(msg::ASSIGN_MULTI_ARRAY, &[name]));
                    }
                }
                None
            }
        }
    }

    // ──────────────────── Call argument validation ────────────────────

    fn stack_arguments(&self, name: &str, kind: CallKind) -> bool {
        let trigger = match kind {
            CallKind::Command => {
                return self
                    .registry
                    .stack_commands
                    .contains(name.trim_start_matches('.'));
            }
            CallKind::Proc if name == "return" => return self.stack_returns,
            CallKind::Proc
                if self
                    .registry
                    .lookup_script_by_trigger("proc", name)
                    .is_some() =>
            {
                "proc"
            }
            CallKind::Proc => "clientscript",
            CallKind::Jump => "label",
        };
        self.registry
            .stack_scripts
            .contains(&format!("{trigger}:{name}"))
    }

    fn expand_call_types(&self, args: &[Expr], types: &[Option<Type>]) -> Vec<Option<Type>> {
        args.iter()
            .zip(types)
            .flat_map(|(expr, ty)| {
                let symbol = match expr {
                    Expr::Identifier(name) if self.registry.lookup_command(name.trim_start_matches('.')).is_some() => {
                        let returns = command_returns(self.registry,name,&[]);
                        return if returns.len() > 1 && returns.first() == ty.as_ref()
                            && !ty.is_some_and(|ty| self.registry.lookup_reference(name,ty).is_some()) {
                            returns.into_iter().map(Some).collect()
                        } else { vec![*ty] };
                    }
                    Expr::ProcCall { name, .. } => self
                        .registry
                        .lookup_script_by_trigger("proc", name)
                        .or_else(|| self.registry.lookup_script_by_trigger("clientscript", name)),
                    Expr::CommandCall { name, args, .. } => {
                        let name = name.trim_start_matches('.');
                        if !self.registry.stack_commands.contains(name)
                            && matches!(self.registry.lookup_command(name).map(|symbol| &symbol.kind),
                                Some(SymbolKind::Command { return_types, .. })
                                if return_types.is_empty()) {
                            return vec![None];
                        }
                        return command_returns(self.registry, name, args)
                            .into_iter()
                            .map(Some)
                            .collect();
                    }
                    _ => None,
                };
                match symbol.map(|symbol| &symbol.kind) {
                    Some(
                        SymbolKind::Script { return_types, .. }
                        | SymbolKind::Command { return_types, .. },
                    ) => return_types.iter().copied().map(Some).collect(),
                    _ => vec![*ty],
                }
            })
            .collect()
    }

    /// The values `args` supply, when every call among them returns a known number.
    fn call_values(&self, args: &[Expr], types: &[Option<Type>]) -> Option<Vec<Option<Type>>> {
        let mut values = Vec::with_capacity(args.len());
        for (arg, ty) in args.iter().zip(types) {
            match arg {
                Expr::ProcCall { name, .. } => {
                    let symbol = self
                        .registry
                        .lookup_script_by_trigger("proc", name)
                        .or_else(|| self.registry.lookup_script_by_trigger("clientscript", name))?;
                    let SymbolKind::Script { return_types, .. } = &symbol.kind else {
                        return None;
                    };
                    values.extend(return_types.iter().copied().map(Some));
                }
                Expr::CommandCall { name, args, .. } => {
                    let name = name.trim_start_matches('.');
                    let returns = if name == "db_getfield" {
                        self.column_types(args.get(1))?
                    } else {
                        command_returns(self.registry, name, args)
                    };
                    if returns.is_empty() {
                        return None;
                    }
                    values.extend(returns.into_iter().map(Some));
                }
                _ => values.extend(self.expand_call_types(from_ref(arg), from_ref(ty))),
            }
        }
        Some(values)
    }

    /// The field types a db column argument reads: all of them, or one slot.
    fn column_types(&self, column: Option<&Expr>) -> Option<Vec<Type>> {
        let Some(Expr::Identifier(column)) = column else {
            return None;
        };
        if let Some(types) = self.registry.dbcolumn_types.get(column) {
            return Some(types.clone());
        }
        let (column, slot) = column.rsplit_once(':')?;
        let types = self.registry.dbcolumn_types.get(column)?;
        Some(vec![*types.get(slot.parse::<usize>().ok()?)?])
    }

    /// Commands that pass their trailing arguments to a script take what that
    /// script declares, after their own fixed arguments.
    #[allow(clippy::too_many_arguments)]
    fn check_variadic_arguments(
        &mut self,
        name: &str,
        command: &str,
        fixed: usize,
        params: &[Type],
        actual_types: &[Option<Type>],
        args: &[Expr],
        line: usize,
    ) {
        let script = Compiler::command_script_trigger(command)
            .zip(args.first())
            .and_then(|(trigger, arg)| match arg {
                Expr::Identifier(script) => self.registry.lookup_script_by_trigger(trigger, script),
                _ => None,
            })
            .and_then(|symbol| match &symbol.kind {
                SymbolKind::Script { param_types, .. } => Some(param_types.clone()),
                _ => None,
            });
        match script {
            Some(script) if params.len() >= fixed => {
                let expected = params[..fixed]
                    .iter()
                    .copied()
                    .chain(script)
                    .collect::<Vec<_>>();
                self.check_call_arguments(
                    name,
                    &expected,
                    actual_types,
                    args,
                    line,
                    CallKind::Command,
                );
            }
            _ if args.len() < fixed => self.error(
                line,
                msg::fmt(
                    msg::GENERIC_TYPE_MISMATCH,
                    &[
                        &format!("{} arg(s)", args.len()),
                        &format!("{fixed} arg(s)"),
                    ],
                ),
            ),
            _ => {}
        }
    }

    fn check_call_arguments(
        &mut self,
        name: &str,
        expected_types: &[Type],
        actual_types: &[Option<Type>],
        args: &[Expr],
        line: usize,
        kind: CallKind,
    ) {
        if args.len() == expected_types.len() {
            for (arg, expected) in args.iter().zip(expected_types) {
                self.warn_if_int_for_boolean(arg, *expected, line);
            }
        }
        if self.stack_arguments(name, kind) {
            if matches!(kind, CallKind::Command)
                && self.registry.component_first_command(name)
                && let Some((arg, ty)) = args.first().zip(actual_types.first())
                && self.expand_call_types(from_ref(arg), from_ref(ty)).len() > 1
            {
                self.error(
                    line,
                    format!("{name}: pass the component as a separate first argument"),
                );
            }
            let actual_types = self.expand_call_types(args, actual_types);
            let actual = actual_types.into_iter().flatten().collect::<Vec<_>>();
            if actual.len() != expected_types.len() {
                self.error(
                    line,
                    format!(
                        "{name} expects {} values, got {}",
                        expected_types.len(),
                        actual.len()
                    ),
                );
            }
            for (index, (&actual, &expected)) in actual.iter().zip(expected_types).enumerate() {
                if !Self::stack_types_compatible(actual, expected) {
                    self.error(
                        line,
                        format!(
                            "{name} argument {}: expected {}, got {}",
                            index + 1,
                            expected.name(),
                            actual.name()
                        ),
                    );
                }
            }
            return;
        }
        // For commands, empty param_types means "signature unknown"
        if expected_types.is_empty() {
            if kind == CallKind::Command {
                return;
            }
            // A single null arg to a no-param proc is valid (null = unit)
            let is_single_null = args.len() == 1 && matches!(&args[0], Expr::NullLiteral);
            if !actual_types.is_empty() && !is_single_null {
                let actual_desc = actual_types
                    .iter()
                    .map(|t| t.map_or("unknown".to_string(), |t| t.name().to_string()))
                    .collect::<Vec<_>>()
                    .join(", ");
                let template = match kind {
                    CallKind::Proc => msg::PROC_NOARGS_EXPECTED,
                    CallKind::Jump => msg::JUMP_NOARGS_EXPECTED,
                    CallKind::Command => msg::COMMAND_NOARGS_EXPECTED,
                };
                self.error(line, msg::fmt(template, &[name, &actual_desc]));
            }
            return;
        }

        // A call passed as an argument supplies each of its return values. When
        // one returns an unknown number, only a matching argument count is checked.
        let (actual_types, counted) = match self.call_values(args, actual_types) {
            Some(values) => (values, true),
            None => (actual_types.to_vec(), false),
        };
        if expected_types.len() != actual_types.len() {
            // The keys a db_find takes follow its column.
            if !counted
                || kind == CallKind::Command
                    && matches!(
                        name.trim_start_matches('.'),
                        "db_find"
                            | "db_find_refine"
                            | "db_find_with_count"
                            | "db_find_refine_with_count"
                            | "db_findbyindex"
                    )
            {
                return;
            }
            self.error(
                line,
                msg::fmt(
                    msg::GENERIC_TYPE_MISMATCH,
                    &[
                        &format!("{} arg(s)", actual_types.len()),
                        &format!("{} arg(s)", expected_types.len()),
                    ],
                ),
            );
            return;
        }

        for (i, (expected, actual)) in expected_types.iter().zip(actual_types.iter()).enumerate() {
            if let Some(actual_ty) = actual
                && !self.types_compatible(*actual_ty, *expected)
            {
                self.error(
                    line,
                    msg::fmt(
                        msg::GENERIC_TYPE_MISMATCH,
                        &[actual_ty.name(), expected.name()],
                    ),
                );
                let _ = i;
            }
        }
    }

    // ──────────────────── Constant expression check ────────────────────

    fn is_constant_expression(&self, expr: &Expr) -> bool {
        match expr {
            Expr::IntLiteral(_)
            | Expr::LongLiteral(_)
            | Expr::StringLiteral(_)
            | Expr::BoolLiteral(_)
            | Expr::NullLiteral
            | Expr::CharLiteral(_)
            | Expr::CoordLiteral(_) => true,
            Expr::ConstantVar(..) => true,
            Expr::Identifier(name) => {
                self.registry.lookup_constant(name).is_some()
                    || self.registry.lookup_entity_id(name).is_some()
                    || self.registry.type_chars.contains_key(name)
                    // Component references: "interface:component"
                    || name.contains(':') && {
                        let parts: Vec<&str> = name.splitn(2, ':').collect();
                        parts.len() == 2
                            && self
                                .registry
                                .lookup_component(parts[0], parts[1])
                                .is_some()
                    }
            }
            // Entity names containing '+' (e.g. cheese+tom_batta): the parser
            // splits these into BinaryOp::Add but codegen recombines them.
            Expr::BinaryOp {
                op: BinOp::Add,
                lhs,
                rhs,
            } => {
                if let (Expr::Identifier(l), Expr::Identifier(r)) = (lhs.as_ref(), rhs.as_ref()) {
                    let combined = format!("{}+{}", l, r);
                    self.registry.lookup_entity_id(&combined).is_some()
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    // ──────────────────── Side-effect analysis ────────────────────

    fn expression_has_side_effects(&self, expr: &Expr) -> bool {
        match expr {
            Expr::CommandCall { .. } | Expr::ProcCall { .. } | Expr::JumpCall { .. } => true,
            Expr::BinaryOp { lhs, rhs, .. } | Expr::LogicalOp { lhs, rhs, .. } => {
                self.expression_has_side_effects(lhs) || self.expression_has_side_effects(rhs)
            }
            Expr::Calc(inner) => self.expression_has_side_effects(inner),
            Expr::JoinedString { parts } => parts.iter().any(|p| {
                if let StringPart::Expr(e) = p {
                    self.expression_has_side_effects(e)
                } else {
                    false
                }
            }),
            _ => false,
        }
    }

    // ──────────────────── Type compatibility ────────────────────
    // Matching TS compiler's registered TypeCheckers (ScriptCompiler.ts:129-189)

    fn stack_types_compatible(actual: Type, expected: Type) -> bool {
        actual == expected
            || matches!(actual, Type::Any | Type::Error)
            || matches!(expected, Type::Any | Type::Error)
            || (actual == Type::Int && expected.base_type() == BaseVarType::Integer)
            || (expected == Type::Int && actual.base_type() == BaseVarType::Integer)
            || matches!(
                (actual, expected),
                (Type::Obj, Type::NamedObj)
                    | (Type::NamedObj, Type::Obj)
                    | (Type::Boolean, Type::IntBool)
                    | (Type::IntBool, Type::Boolean)
                    | (Type::Long, Type::ClanForumQfc)
                    | (Type::ClanForumQfc, Type::Long)
            )
    }

    fn types_compatible(&self, actual: Type, expected: Type) -> bool {
        // Rule 1: Any accepts anything
        if expected == Type::Any {
            return true;
        }
        // Rule 2: Error on either side prevents cascading
        if expected == Type::Error || actual == Type::Error {
            return true;
        }
        // Rule 3: Exact match
        if actual == expected {
            return true;
        }
        // Rule 4 (server): obj and namedobj are interchangeable
        if (expected == Type::Obj && actual == Type::NamedObj)
            || (expected == Type::NamedObj && actual == Type::Obj)
        {
            return true;
        }
        // Rule 5: Any actual also matches (symmetric with rule 1)
        if actual == Type::Any {
            return true;
        }
        // Rule 6: Int widens to any integer-base named type. Scripts use
        // `def_int` for computed IDs (interface, component, npc, etc.) and
        // pass them to commands expecting a named type. The reverse (named
        // type → int) is NOT allowed — catches errors like passing
        // npc_mode to tostring(int).
        if actual == Type::Int && expected.base_type() == BaseVarType::Integer {
            return true;
        }
        // Rule 7: Boolean and Obj narrow to Int. These types are
        // semantically raw integers (boolean=0/1, obj=entity ID) and
        // scripts pass them to int-typed commands like assert_eq.
        if matches!(actual, Type::Boolean | Type::Obj) && expected == Type::Int {
            return true;
        }
        // Rule 8 (production only): integer-base interchangeability. Any two
        // integer-base named types (interface, queue, timer, label, obj, …) are
        // mutually compatible *outside* test scripts. This restores the
        // pre-#testscript behaviour: hint-based resolution isn't yet complete
        // enough to pick the right namespace when a name exists in several
        // (e.g. a `queue` shadowed by an interface of the same name), so without
        // this, valid production scripts — especially 225 content — false
        // positive. The strict Rules 6–7 still apply under `#testscript`, where
        // assertions (assert_eq, …) need exact types.
        if !self.current_script_is_test
            && actual.base_type() == BaseVarType::Integer
            && expected.base_type() == BaseVarType::Integer
        {
            return true;
        }
        false
    }

    /// A boolean given an int, written out (`1`) or as a constant (`^true`):
    /// it works, but `true` and `false` are the boolean's own values.
    fn warn_if_int_for_boolean(&mut self, expr: &Expr, expected: Type, line: usize) {
        if expected != Type::Boolean {
            return;
        }
        let (shown, value) = match expr {
            Expr::IntLiteral(value) => (format!("`{value}` is an int"), *value),
            Expr::ConstantVar(name, _) => match self
                .registry
                .lookup_constant(name)
                .map(|symbol| &symbol.kind)
            {
                Some(SymbolKind::Constant {
                    const_type,
                    int_value: Some(value),
                    ..
                }) if *const_type != Type::Boolean => {
                    (format!("`^{name}` is an int constant"), *value)
                }
                _ => return,
            },
            _ => return,
        };
        let takes = match value {
            0 => "`false`",
            1 => "`true`",
            _ => "`true` or `false`",
        };
        self.warning(line, format!("{shown}; a boolean takes {takes}"));
    }

    /// Lint a value-context expression (declaration initializer / assignment
    /// RHS, or a standalone expression statement): a lone bare command
    /// reference there compiles to the command's opcode (an int literal),
    /// not the result of calling it. Passing a command's opcode as an
    /// *argument* (e.g. `wait_for(mes, 20)`) is a legitimate test pattern,
    /// which is why this only fires in value/statement contexts — not on
    /// command/proc arguments. Returns true if a warning was emitted.
    fn warn_if_bare_command_value(&mut self, expr: &Expr, line: usize) -> bool {
        if let Expr::Identifier(name) = expr {
            let requires_args = self
                .registry
                .command_param_types
                .get(name)
                .is_some_and(|p| !p.is_empty());
            // Only commands (not constants/entities/locals) reach here as a
            // mistake; the registry lookup confirms it's a command.
            if requires_args && self.registry.lookup_command(name).is_some() {
                self.warning(
                    line,
                    msg::fmt(msg::COMMAND_BARE_REQUIRES_ARGS, &[name, name]),
                );
                return true;
            }
        }
        false
    }

    // ──────────────────── Diagnostic helpers ────────────────────

    fn emit_type_mismatch(&mut self, line: usize, actual: Type, expected: Type) {
        self.error(
            line,
            msg::fmt(
                msg::GENERIC_TYPE_MISMATCH,
                &[actual.name(), expected.name()],
            ),
        );
    }

    fn error(&mut self, line: usize, message: String) {
        self.diagnostics.error(
            self.file_path.clone(),
            line,
            0,
            message,
            Phase::TypeChecking,
        );
    }

    fn warning(&mut self, line: usize, message: String) {
        self.diagnostics.warning(
            self.file_path.clone(),
            line,
            0,
            message,
            Phase::TypeChecking,
        );
    }

    /// Emit a warning with attached Help (and optional Suggestion) in one
    /// call — mirrors `warning` but threads a `Help` block through.
    fn warning_with_help(&mut self, line: usize, message: String, help: crate::diagnostics::Help) {
        use crate::diagnostics::{Diagnostic, Severity};
        self.diagnostics.add(Diagnostic {
            file: self.file_path.clone(),
            line,
            column: 0,
            message,
            severity: Severity::Warning,
            phase: Phase::TypeChecking,
            help: vec![help],
        });
    }

    /// Emit UNRESOLVED_ENTITY_REF with a "did you mean?" suggestion list
    /// pulled from the nearest names in the expected type's entity table.
    fn emit_unresolved_entity_warning(&mut self, line: usize, name: &str, expected: Type) {
        use crate::diagnostics::{Applicability, Help};

        let message = msg::fmt(msg::UNRESOLVED_ENTITY_REF, &[name, expected.name()]);

        let near = self.near_entity_names(name, expected, 2, 3);
        let help_message = if near.is_empty() {
            format!(
                "Check the `{}` pack/registry for the canonical name, or remove \
                 the reference if it's stale.",
                expected.name()
            )
        } else {
            let suggestions = near
                .iter()
                .map(|n| format!("`{}`", n))
                .collect::<Vec<_>>()
                .join(", ");
            format!("Did you mean one of: {}?", suggestions)
        };

        self.warning_with_help(
            line,
            message,
            Help {
                message: help_message,
                suggestions: Vec::new(),
                applicability: Applicability::MaybeIncorrect,
            },
        );
    }

    /// Emit PREFER_BARE_IDENT with a one-line rewrite suggestion.
    fn emit_prefer_bare_ident_warning(&mut self, line: usize, name: &str, expected: Type) {
        use crate::diagnostics::{Applicability, Help};

        let message = msg::fmt(msg::PREFER_BARE_IDENT, &[name, expected.name()]);
        self.warning_with_help(
            line,
            message,
            Help {
                message: format!(
                    "Replace `\"{}\"` with the bare identifier `{}` — same \
                     resolution, one fewer layer of indirection.",
                    name, name
                ),
                suggestions: Vec::new(),
                applicability: Applicability::MachineApplicable,
            },
        );
    }

    /// Search the registry for up to `limit` entity names whose edit distance
    /// from `name` is within `max_edits`.
    ///
    /// Optimized for large registries (100k+ entries) via:
    ///   1. Length pre-filter — skip candidates whose byte length differs by
    ///      more than `max_edits` (eliminates 90%+ without any computation).
    ///   2. Bounded Levenshtein — early-terminates rows whose minimum exceeds
    ///      the threshold.
    fn near_entity_names(
        &self,
        name: &str,
        expected: Type,
        max_edits: usize,
        limit: usize,
    ) -> Vec<String> {
        use std::collections::HashSet;
        let target = name.to_lowercase();
        let target_len = target.len();
        let mut seen: HashSet<String> = HashSet::new();
        let mut scored: Vec<(usize, String)> = Vec::new();

        let consider =
            |cand: &str, scored: &mut Vec<(usize, String)>, seen: &mut HashSet<String>| {
                if cand.len().abs_diff(target_len) > max_edits {
                    return;
                }
                let key = cand.to_lowercase();
                if !seen.insert(key.clone()) {
                    return;
                }
                let d = levenshtein_bounded(&target, &key, max_edits);
                if d == 0 || d > max_edits {
                    return;
                }
                scored.push((d, cand.to_string()));
            };

        for (cand, entry) in self.registry.entity_ids.iter() {
            if entry.variants.iter().any(|(t, _)| *t == expected) {
                consider(cand, &mut scored, &mut seen);
            }
        }
        for (cand, entry) in self.registry.entity_ids.iter() {
            if entry.primary.is_some() {
                consider(cand, &mut scored, &mut seen);
            }
        }

        scored.sort_by_key(|(d, _)| *d);
        scored.into_iter().take(limit).map(|(_, n)| n).collect()
    }
}

/// Levenshtein edit distance with early termination. Returns `max + 1`
/// if the true distance exceeds `max`, avoiding full-matrix computation
/// for distant strings.
fn levenshtein_bounded(a: &str, b: &str, max: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    if n.abs_diff(m) > max {
        return max + 1;
    }
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut curr = vec![0usize; m + 1];
    for i in 1..=n {
        curr[0] = i;
        let mut row_min = curr[0];
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
            row_min = row_min.min(curr[j]);
        }
        if row_min > max {
            return max + 1;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[m]
}

/// An RS2 bare identifier must start with a letter / underscore and
/// consist only of `[A-Za-z0-9_+]` (the `+` variant is supported via the
/// parser's `cheese+tom_batta` handling). Names with spaces or other
/// characters must use the quoted string form.
fn is_valid_bare_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '+')
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum CallKind {
    Command,
    Proc,
    Jump,
}
