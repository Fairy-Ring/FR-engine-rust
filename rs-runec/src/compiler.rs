use crate::arguments::{
    command_hints, command_parameters, command_returns, expression_types, positional_hints,
    proc_hints, stack_hints, takes_type_keyword,
};
use crate::bytecode::*;
use crate::clientscript::decompile::inference::written_end;
use crate::clientscript::hooks;
use crate::parser::*;
use crate::symbol::{SymbolKind, SymbolRegistry, SymbolTable};
use crate::types::{BaseVarType, Type};
use std::collections::HashMap;
use std::ops::Range;
use std::slice::from_ref;

/// Shared lowering for RS2, CS2 and target-selected global sources. Binary
/// encoding and storage are separate from this phase.
pub fn compile_file(
    file: &ScriptFile,
    label: &std::path::Path,
    registry: &SymbolRegistry,
    client: bool,
    diagnostics: &mut crate::diagnostics::DiagnosticsCollector,
) -> Vec<CompiledScript> {
    let mut compiler = Compiler::new(registry);
    compiler.client = client;
    let mut compiled = Vec::with_capacity(file.scripts.len());
    for script in file
        .scripts
        .iter()
        .filter(|script| script.trigger != "command")
    {
        if let Some(mut script) = compiler.compile_checked(script, label, diagnostics) {
            script.source_path = label.to_string_lossy().into_owned();
            compiled.push(script);
        }
    }
    compiled
}

/// Code generator that transforms parsed AST into bytecode instructions.
pub struct Compiler<'a> {
    pub implicit_return: bool,
    client: bool,
    loop_depth: usize,
    pub errors: Vec<String>,
    labels: HashMap<String, usize>,
    label_jumps: Vec<(usize, String)>,
    label_switches: Vec<(usize, usize, String)>,
    /// Borrowed read-only during code generation, so many `Compiler`s can share
    /// one registry across threads (each thread builds its own scratch state).
    pub registry: &'a SymbolRegistry,
    /// Return types of the currently-compiling script (used for type hints in return statements).
    current_return_types: Vec<Type>,
    stack_returns: bool,
    /// The line number of the currently-compiling statement.
    current_stmt_line: usize,
    trace: Option<Vec<ExpressionTrace>>,
}

pub(crate) struct ExpressionTrace {
    pub expression: usize,
    pub instructions: Range<usize>,
    pub operation: Option<usize>,
    pub signature: Option<(Vec<Type>, Vec<Type>)>,
}

impl<'a> Compiler<'a> {
    /// Checked emission for hosts that need structured errors rather than a
    /// partially generated script. The source label is never opened.
    pub fn compile_checked(
        &mut self,
        script: &ScriptDeclaration,
        label: &std::path::Path,
        diagnostics: &mut crate::diagnostics::DiagnosticsCollector,
    ) -> Option<CompiledScript> {
        let compiled = self.compile_script(script);
        for error in &self.errors {
            diagnostics.error(
                label.to_path_buf(),
                script.line,
                0,
                error.clone(),
                crate::diagnostics::Phase::CodeGeneration,
            );
        }
        self.errors.is_empty().then_some(compiled)
    }

    pub fn new(registry: &'a SymbolRegistry) -> Self {
        Compiler {
            implicit_return: true,
            client: false,
            loop_depth: 0,
            errors: Vec::new(),
            labels: HashMap::new(),
            label_jumps: Vec::new(),
            label_switches: Vec::new(),
            registry,
            current_return_types: Vec::new(),
            stack_returns: false,
            current_stmt_line: 0,
            trace: None,
        }
    }

    pub(crate) fn compile_traced(
        &mut self,
        script: &ScriptDeclaration,
        client: bool,
    ) -> (CompiledScript, Vec<ExpressionTrace>) {
        self.client = client;
        self.trace = Some(Vec::new());
        let compiled = self.compile_script(script);
        (compiled, self.trace.take().unwrap_or_default())
    }

    /// Compile a single script declaration into bytecode.
    pub fn compile_script(&mut self, script: &ScriptDeclaration) -> CompiledScript {
        self.labels.clear();
        self.label_jumps.clear();
        self.label_switches.clear();
        self.errors.clear();
        self.loop_depth = 0;
        let id = self
            .registry
            .script_id_for_trigger(&script.trigger, &script.name)
            .or_else(|| self.registry.script_id(&script.name))
            .unwrap_or(-1);
        let full_name = format!("[{},{}]", script.trigger, script.name);
        let mut compiled = CompiledScript::new(full_name, id);
        compiled.trigger = script.trigger.clone();
        compiled.lookup_key =
            Self::compute_lookup_key(&script.trigger, &script.name, self.registry);
        compiled.param_types = script.params.iter().map(|p| p.param_type).collect();
        let mut locals = SymbolTable::new();

        // Register parameters — push to LocalTable AND define in SymbolTable
        for param in &script.params {
            let slot = compiled
                .local_table
                .push_param(param.name.clone(), param.param_type);
            locals.define(
                param.name.clone(),
                SymbolKind::ScriptParam {
                    param_type: param.param_type,
                    slot,
                },
            );
        }

        // Compile body statements
        self.current_return_types = script.return_types.clone();
        self.stack_returns = self
            .registry
            .stack_scripts
            .contains(&format!("{}:{}", script.trigger, script.name));
        for stmt in &script.body {
            self.compile_statement(stmt, &mut compiled, &mut locals);
        }

        let written_end = written_end(&script.body, &script.return_types);
        let implicit_return = self.implicit_return && !(self.client && written_end);
        for ret_type in script.return_types.iter().filter(|_| implicit_return) {
            match ret_type.base_type() {
                BaseVarType::Integer => {
                    compiled.push(Instruction::push_int(ret_type.default_return_value()))
                }
                BaseVarType::String => compiled.push_string(String::new()),
                BaseVarType::Long => compiled.push(Instruction::push_long(0)),
            }
        }
        if implicit_return {
            compiled.push(Instruction::simple(Opcode::Return));
        }
        for (pc, label) in &self.label_jumps {
            if let Some(&target) = self.labels.get(label) {
                compiled.patch_jump(*pc, target);
            } else {
                self.errors.push(format!("Unknown label {label}"));
            }
        }
        for (table, case, label) in &self.label_switches {
            if let Some(&target) = self.labels.get(label) {
                compiled.switch_tables[*table][*case].1 = target;
            } else {
                self.errors.push(format!("Unknown switch label {label}"));
            }
        }

        // Set local variable counts from LocalTable (matching TS getLocalCount/getParameterCount)
        compiled.int_local_count = compiled.local_table.get_local_count(BaseVarType::Integer);
        compiled.string_local_count = compiled.local_table.get_local_count(BaseVarType::String);
        compiled.long_local_count = compiled.local_table.get_local_count(BaseVarType::Long);
        compiled.int_arg_count = compiled.local_table.get_param_count(BaseVarType::Integer);
        compiled.string_arg_count = compiled.local_table.get_param_count(BaseVarType::String);
        compiled.long_arg_count = compiled.local_table.get_param_count(BaseVarType::Long);

        compiled
    }

    fn emit_line(line: usize, out: &mut CompiledScript) {
        out.push(Instruction::new(
            Opcode::LineNumber,
            Operand::Int(line as i32),
        ));
    }

    fn emit_arithmetic(&mut self, opcode: Opcode, out: &mut CompiledScript) {
        let name = match opcode {
            Opcode::Add => "add",
            Opcode::Sub => "sub",
            Opcode::Multiply => "multiply",
            Opcode::Divide => "divide",
            Opcode::Modulo => "modulo",
            Opcode::And => "and",
            Opcode::Or => "or",
            _ => unreachable!(),
        };
        if let Some(code) = self.registry.command_opcode(name) {
            out.push(Instruction::new(Opcode::Command, Operand::Int(code)));
        } else if self.registry.profile.is_some() {
            self.errors.push(format!(
                "Arithmetic requires the '{name}' command in the supplied engine profile"
            ));
        } else {
            out.push(Instruction::simple(opcode));
        }
    }

    fn emit_comparison_value(
        branch_opcode: Opcode,
        fallthrough_value: i32,
        branch_value: i32,
        out: &mut CompiledScript,
    ) {
        let branch_pos = out.len();
        out.push(Instruction::new(branch_opcode, Operand::JumpTarget(0)));
        out.push(Instruction::push_int(fallthrough_value));
        let jump_pos = out.len();
        out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));
        let branch_target = out.len();
        out.push(Instruction::push_int(branch_value));
        let end_pos = out.len();
        out.patch_jump(branch_pos, branch_target);
        out.patch_jump(jump_pos, end_pos);
    }

    fn compile_statement(
        &mut self,
        stmt: &Statement,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
    ) {
        // Track the statement's line for re-emission after multi-line call arguments.
        match stmt {
            Statement::VarDeclaration { line, .. }
            | Statement::ArrayDeclaration { line, .. }
            | Statement::Assignment { line, .. }
            | Statement::If { line, .. }
            | Statement::While { line, .. }
            | Statement::Switch { line, .. }
            | Statement::Return { line, .. }
            | Statement::Expression { line, .. }
            | Statement::OrphanCase { line, .. } => {
                self.current_stmt_line = *line;
            }
            Statement::Empty => {}
        }
        match stmt {
            Statement::VarDeclaration {
                var_type,
                name,
                value,
                line,
            } => {
                // Push to LocalTable for slot assignment (matching TS locals.all.push)
                let slot = out.local_table.push_local(name.clone(), *var_type, false);
                // Also define in SymbolTable for scoped name resolution
                locals.define(
                    name.clone(),
                    SymbolKind::LocalVar {
                        var_type: *var_type,
                        slot,
                        is_array: false,
                    },
                );

                if self.client
                    && self.loop_depth == 0
                    && value.is_none()
                    && (var_type.base_type() == BaseVarType::Long
                        || (var_type.base_type() == BaseVarType::Integer
                            && var_type.default_int_value() == 0))
                {
                    return;
                }

                if let Some(init) = value {
                    // With initial value: LineNumber BEFORE the expression.
                    // The arg-based LineNumber emission in calls may override this via writer
                    // deduplication (same-PC rule keeps the last line number).
                    Self::emit_line(*line, out);
                    // Use the declared var type as a hint so identifiers resolve to the
                    // correct entity ID (e.g. `def_npc_stat $x = magic` → npc_stat id=5, not stat id=6).
                    self.compile_expr_hinted(init, out, locals, Some(*var_type));
                    // Emit LineNumber(stmt_line) again before the pop instruction.
                    // For multi-line init calls, this re-anchors the pop to the statement's line.
                    // Writer deduplication handles same-line cases (no extra entry emitted).
                    Self::emit_line(*line, out);
                } else {
                    // No initial value: Java pushes default BEFORE the LineNumber
                    match var_type.base_type() {
                        BaseVarType::Integer => {
                            out.push(Instruction::push_int(var_type.default_int_value()))
                        }
                        BaseVarType::String => out.push_string(String::new()),
                        BaseVarType::Long => out.push(Instruction::push_long(0)),
                    }
                    Self::emit_line(*line, out);
                }

                // Pop into local variable slot
                let pop_opcode = match var_type.base_type() {
                    BaseVarType::Integer => Opcode::PopIntLocal,
                    BaseVarType::String => Opcode::PopStringLocal,
                    BaseVarType::Long => Opcode::PopLongLocal,
                };
                out.push(Instruction::new(pop_opcode, Operand::Int(slot)));
            }

            Statement::ArrayDeclaration {
                element_type,
                name,
                size,
                line,
            } => {
                Self::emit_line(*line, out);
                let slot = locals
                    .lookup(name)
                    .and_then(|symbol| {
                        if let SymbolKind::LocalVar {
                            slot,
                            is_array: true,
                            ..
                        } = symbol.kind
                        {
                            Some(slot)
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| {
                        let slot = out
                            .local_table
                            .push_local(name.clone(), *element_type, true);
                        match array_name(name) {
                            Some((_, number)) => number,
                            _ => slot,
                        }
                    });
                if !(0..5).contains(&slot) {
                    self.errors.push(format!(
                        "Array '${name}' uses slot {slot}; only array slots 0 through 4 are available."
                    ));
                }
                locals.define(
                    name.clone(),
                    SymbolKind::LocalVar {
                        var_type: *element_type,
                        slot,
                        is_array: true,
                    },
                );

                if matches!(size, Expr::NullLiteral) {
                    return;
                }
                // Push array size
                self.compile_expr(size, out, locals);

                // Emit define array
                let type_char = element_type.to_char() as u8;
                out.push(Instruction::new(
                    Opcode::DefineArray,
                    Operand::ArrayDef(slot, type_char),
                ));

                let _ = line;
            }

            Statement::Assignment {
                target,
                value,
                line,
            } => {
                Self::emit_line(*line, out);
                // Infer the target type to use as a hint when compiling the value.
                let target_type_hint = self.infer_target_type(target, locals);
                if let Expr::ArrayAccess { name, index } = target {
                    self.compile_expr(index, out, locals);
                    self.compile_expr_hinted(value, out, locals, target_type_hint);
                    if let Some(symbol) = locals.lookup(name)
                        && let SymbolKind::LocalVar { slot, .. } = symbol.kind
                    {
                        out.push(Instruction::new(Opcode::PopArrayInt, Operand::Int(slot)));
                    }
                    return;
                }
                if let Expr::Tuple(values) = value {
                    let targets = match target {
                        Expr::MultiAssign(targets, _) => targets.as_slice(),
                        _ => from_ref(target),
                    };
                    let types: Vec<_> = targets
                        .iter()
                        .filter_map(|target| self.infer_target_type(target, locals))
                        .collect();
                    let hints = stack_hints(self.registry, &types, values, locals);
                    for (value, hint) in values.iter().zip(hints) {
                        self.compile_expr_hinted(value, out, locals, hint);
                    }
                } else {
                    self.compile_expr_hinted(value, out, locals, target_type_hint);
                }
                self.compile_store(target, out, locals);
            }

            Statement::If {
                condition,
                body,
                else_if,
                else_body,
                else_line,
                line,
            } => {
                Self::emit_line(*line, out);
                self.compile_if(condition, body, else_if, else_body, *else_line, out, locals);
            }

            Statement::While {
                condition,
                body,
                line,
            } => {
                Self::emit_line(*line, out);
                let loop_start = out.len();

                // Java pattern: BranchTrue(body) + Branch(exit) before body
                let (true_positions, false_positions) =
                    self.compile_condition(condition, out, locals);

                // Patch true branches to body_start
                let body_start = out.len();
                for pos in &true_positions {
                    out.patch_jump(*pos, body_start);
                }

                // Compile body
                self.loop_depth += 1;
                for s in body {
                    self.compile_statement(s, out, locals);
                }
                self.loop_depth -= 1;

                // Jump back to loop start
                out.push(Instruction::new(
                    Opcode::Branch,
                    Operand::JumpTarget(loop_start),
                ));

                // Patch false branches to exit
                let exit_pos = out.len();
                for pos in &false_positions {
                    out.patch_jump(*pos, exit_pos);
                }
            }

            Statement::Switch {
                switch_type,
                expr,
                cases,
                default,
                default_index,
                line,
            } => {
                Self::emit_line(*line, out);
                self.compile_switch(
                    switch_type,
                    expr,
                    cases,
                    default,
                    *default_index,
                    out,
                    locals,
                );
            }

            Statement::Return { values, line } => {
                Self::emit_line(*line, out);
                let return_types = self.current_return_types.clone();
                let hints = if self.stack_returns {
                    positional_hints(self.registry, &return_types, values, locals)
                } else {
                    (0..values.len())
                        .map(|i| return_types.get(i).copied())
                        .collect()
                };
                for (val, hint) in values.iter().zip(hints) {
                    self.compile_expr_hinted(val, out, locals, hint);
                }
                out.push(Instruction::simple(Opcode::Return));
            }

            Statement::Expression { expr, line } => {
                let trace_start = out.len();
                // Java compiler behavior: for CommandCall expressions, leading ConstantVar
                // args that resolve to strings are pushed BEFORE the LineNumber instruction.
                let cmd_args_offset = if let Expr::CommandCall { name, args, .. } = expr {
                    let n = self.count_pre_stmt_string_args(name, args);
                    if n > 0 {
                        // The reference compiler emits LineNumber(stmt_line - 1) before the
                        // pre-stmt string args, but ONLY when the first pre-stmt arg is a
                        // string constant (^name). Null literals and string literals don't
                        // trigger the line-1 emission.
                        let first_is_const = matches!(&args[0], Expr::ConstantVar(..));
                        if first_is_const && *line > 1 {
                            Self::emit_line(*line - 1, out);
                        }
                        let lookup = name.strip_prefix('.').unwrap_or(name);
                        let ptypes: Vec<Type> = self
                            .registry
                            .command_param_types
                            .get(lookup)
                            .cloned()
                            .unwrap_or_default();
                        for (j, arg) in args[..n].iter().enumerate() {
                            let hint = ptypes.get(j).copied();
                            self.compile_expr_hinted(arg, out, locals, hint);
                        }
                    }
                    n
                } else {
                    0
                };
                Self::emit_line(*line, out);
                if cmd_args_offset > 0 {
                    if let Expr::CommandCall {
                        name,
                        args,
                        arg_lines,
                        call_line: _,
                    } = expr
                    {
                        self.compile_command_call_args_from(
                            name,
                            args,
                            arg_lines,
                            cmd_args_offset,
                            out,
                            locals,
                        );
                        self.trace_expression(expr, trace_start, out, locals);
                    }
                } else {
                    self.compile_expr(expr, out, locals);
                }
                // If the expression is a proc/label call that returns values in statement
                // context (unused), Java emits POP_INT/STRING_DISCARD for each return value.
                let return_types: Option<Vec<Type>> = match expr {
                    Expr::ProcCall { name, .. } => self
                        .registry
                        .lookup_script_by_trigger("proc", name)
                        .or_else(|| self.registry.lookup_script_by_trigger("clientscript", name))
                        .and_then(|sym| {
                            if let SymbolKind::Script { return_types, .. } = &sym.kind {
                                Some(return_types.clone())
                            } else {
                                None
                            }
                        }),
                    Expr::JumpCall { name, .. } => self
                        .registry
                        .lookup_script_by_trigger("label", name)
                        .and_then(|sym| {
                            if let SymbolKind::Script { return_types, .. } = &sym.kind {
                                Some(return_types.clone())
                            } else {
                                None
                            }
                        }),
                    Expr::CommandCall { name, args, .. } => {
                        Some(command_returns(self.registry, name, args))
                    }
                    Expr::Identifier(name) => Some(command_returns(self.registry, name, &[])),
                    _ => None,
                };
                if let Some(mut ret_types) = return_types {
                    // A client script drops a call's values a stack at a time.
                    if self.client {
                        ret_types.sort_by_key(|ty| match ty.base_type() {
                            BaseVarType::Integer => 0,
                            BaseVarType::String => 1,
                            BaseVarType::Long => 2,
                        });
                    }
                    for ret_type in ret_types.iter().rev() {
                        match ret_type.base_type() {
                            BaseVarType::Integer => {
                                out.push(Instruction::simple(Opcode::PopIntDiscard))
                            }
                            BaseVarType::String => {
                                out.push(Instruction::simple(Opcode::PopStringDiscard))
                            }
                            BaseVarType::Long => {
                                out.push(Instruction::simple(Opcode::PopLongDiscard))
                            }
                        }
                    }
                }
            }
            Statement::OrphanCase { .. } => {}
            Statement::Empty => {}
        }
    }

    #[allow(clippy::too_many_arguments, clippy::only_used_in_recursion)]
    fn compile_if(
        &mut self,
        condition: &Expr,
        body: &[Statement],
        else_if: &[(Expr, Vec<Statement>, usize)],
        else_body: &Option<Vec<Statement>>,
        else_line: usize,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
    ) {
        let mut end_jumps = Vec::new();

        // Java pattern: BranchTrue(body) + Branch(else/end)
        let (true_positions, false_positions) = self.compile_condition(condition, out, locals);

        // Patch true branches to body_start
        let body_start = out.len();
        for pos in &true_positions {
            out.patch_jump(*pos, body_start);
        }

        // Compile if body
        for s in body {
            self.compile_statement(s, out, locals);
        }

        if !else_if.is_empty() || else_body.is_some() {
            let end_jump_pos = out.len();
            out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));
            end_jumps.push(end_jump_pos);
        }

        // Patch false branches to else_start (right after body's Branch)
        let else_start = out.len();
        for pos in &false_positions {
            out.patch_jump(*pos, else_start);
        }

        if !else_if.is_empty() {
            // Java compiles else-if as nested: else { if (cond) { ... } else if ... }
            // Each nesting level adds one extra Branch wrapper at the end.
            let (first_cond, first_body, first_line) = &else_if[0];
            let remaining = &else_if[1..];
            // Emit line number for the else-if condition (Java does this)
            Self::emit_line(*first_line, out);
            self.compile_if(
                first_cond, first_body, remaining, else_body, else_line, out, locals,
            );
        } else if let Some(else_stmts) = else_body {
            // Plain else body
            for s in else_stmts {
                self.compile_statement(s, out, locals);
            }
        }

        // Patch all end-jumps to here
        let end_pos = out.len();
        for pos in end_jumps {
            out.patch_jump(pos, end_pos);
        }
    }

    /// Count how many leading args are string-type expressions that should be pushed
    /// BEFORE LineNumber in statement context (Neptune behavior).
    /// This includes: string constants (^name), string literals, and null literals
    /// when the command parameter type is string.
    fn count_pre_stmt_string_args(&self, name: &str, args: &[Expr]) -> usize {
        // Look up command parameter types to determine if null args are string-typed
        let lookup_name = name.strip_prefix('.').unwrap_or(name);
        let param_types: Vec<Type> = self
            .registry
            .command_param_types
            .get(lookup_name)
            .cloned()
            .unwrap_or_default();

        let mut count = 0;
        for (i, arg) in args.iter().enumerate() {
            let is_string_param = param_types
                .get(i)
                .map(|t| t.base_type() == crate::types::BaseVarType::String)
                .unwrap_or(false);

            match arg {
                Expr::ConstantVar(cname, _) => {
                    if let Some(sym) = self.registry.lookup_constant(cname)
                        && let SymbolKind::Constant {
                            string_value: Some(_),
                            ..
                        } = &sym.kind
                    {
                        count += 1;
                        continue;
                    }
                    break;
                }
                Expr::NullLiteral if is_string_param => {
                    count += 1;
                    continue;
                }
                _ => break,
            }
        }
        count
    }

    /// Test-harness commands (`test_op`, `wait_for`) accept a bare trigger or
    /// command NAME in an `int` parameter and want it lowered to the trigger
    /// byte / command opcode (e.g. `test_op(oploc1, ...)` → byte,
    /// `wait_for(mes, ...)` → opcode). This is scoped to those commands ONLY,
    /// so general identifier resolution is unchanged from pre-test behavior — a
    /// command that shares a trigger's name (e.g. `if_close`) still compiles to
    /// its command opcode everywhere else. Returns true (and emits the push) if
    /// `arg` was handled here.
    fn try_emit_test_command_id_arg(
        &self,
        lookup_name: &str,
        arg: &Expr,
        hint: Option<Type>,
        out: &mut CompiledScript,
    ) -> bool {
        if !matches!(lookup_name, "test_op" | "wait_for") || hint != Some(Type::Int) {
            return false;
        }
        let Expr::Identifier(ident) = arg else {
            return false;
        };
        if ident.contains(':') {
            return false;
        }
        if let Some(trigger_byte) = self
            .registry
            .trigger(ident)
            .and_then(|trigger| trigger.byte)
        {
            out.push(Instruction::push_int(trigger_byte as i32));
            return true;
        }
        if let Some(sym) = self
            .registry
            .lookup_command(ident.strip_prefix('.').unwrap_or(ident))
            && let SymbolKind::Command { opcode, .. } = &sym.kind
        {
            let opcode = *opcode;
            out.push(Instruction::push_int(opcode));
            return true;
        }
        false
    }

    /// Compile a CommandCall expression starting at `args_start` (skipping already-pushed args).
    fn compile_command_call_args_from(
        &mut self,
        name: &str,
        args: &[Expr],
        arg_lines: &[usize],
        args_start: usize,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
    ) {
        let (lookup_name, cmd_index) = if let Some(stripped) = name.strip_prefix('.') {
            (stripped, 1u8)
        } else {
            (name, 0u8)
        };
        let param_types: Vec<Type> = self
            .registry
            .command_param_types
            .get(lookup_name)
            .cloned()
            .unwrap_or_default();
        let script_trigger = Self::command_script_trigger(lookup_name);
        let variadic_info = Self::command_variadic_info(lookup_name);

        for (i, arg) in args.iter().enumerate() {
            if i < args_start {
                continue;
            }
            if let Some(&al) = arg_lines.get(i)
                && al > 0
            {
                Self::emit_line(al, out);
            }
            if i == 0
                && let Some(trigger) = script_trigger
                && let Expr::Identifier(script_name) = arg
            {
                let script_id = self
                    .registry
                    .script_id_for_trigger(trigger, script_name)
                    .or_else(|| self.registry.proc_script_id(script_name))
                    .or_else(|| self.registry.script_id(script_name))
                    .unwrap_or(-1);
                out.push(Instruction::push_int(script_id));
                continue;
            }
            let hint = param_types.get(i).copied();
            if self.try_emit_test_command_id_arg(lookup_name, arg, hint, out) {
                continue;
            }
            self.compile_expr_hinted(arg, out, locals, hint);
        }

        if let Some(fixed_arg_count) = variadic_info {
            let variadic_args = if args.len() > fixed_arg_count {
                &args[fixed_arg_count..]
            } else {
                &[]
            };
            let type_desc: String = variadic_args
                .iter()
                .map(|arg| self.infer_type_char(arg, locals))
                .collect();
            out.push_string(type_desc);
        }

        let cmd_sym = self
            .registry
            .lookup_command(lookup_name)
            .or_else(|| {
                lookup_name.strip_suffix('*').and_then(|base| {
                    let vararg_name = format!("{}vararg", base);
                    self.registry.lookup_command(&vararg_name)
                })
            })
            .cloned();
        if let Some(sym) = cmd_sym {
            if let SymbolKind::Command { opcode, .. } = &sym.kind {
                let encoded = opcode | ((cmd_index as i32) << 16);
                out.push(Instruction::new(Opcode::Command, Operand::Int(encoded)));
            }
        } else {
            let cmd_name_idx = out.intern_str(name.to_string());
            out.push(Instruction::new(
                Opcode::Command,
                Operand::Str(cmd_name_idx),
            ));
        }
    }

    /// Compile a condition expression emitting Java-style BranchTrue + Branch pair.
    /// Returns (true_branch_positions, false_branch_positions):
    ///   true_branch_positions  = indices of BranchXxx instructions that jump to the body
    ///   false_branch_positions = indices of Branch instructions that jump to the else/end
    fn compile_condition(
        &mut self,
        condition: &Expr,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
    ) -> (Vec<usize>, Vec<usize>) {
        match condition {
            Expr::BinaryOp { op, lhs, rhs } => {
                // Infer lhs type to use as hint for rhs (type-aware entity ID resolution).
                let lhs_type_hint = self.infer_type(lhs, locals);
                self.compile_expr(lhs, out, locals);
                let rhs_start = out.len();
                self.compile_expr_hinted(rhs, out, locals, lhs_type_hint);

                // The client's compiler turns any `= 0` or `= 1` into these
                // branches, whatever the type, and never does for `!`.
                let shortens = if self.client {
                    *op == BinOp::Eq
                } else {
                    matches!(rhs.as_ref(), Expr::BoolLiteral(_))
                        && matches!(op, BinOp::Eq | BinOp::NotEq)
                };
                if shortens
                    && let [
                        Instruction {
                            opcode: Opcode::PushConstantInt,
                            operand: Operand::Int(value @ (0 | 1)),
                        },
                    ] = &out.instructions[rhs_start..]
                {
                    let opcode = if *value == 1 {
                        Opcode::BranchIfTrue
                    } else {
                        Opcode::BranchIfFalse
                    };
                    out.instructions.pop();
                    let equal = out.len();
                    out.push(Instruction::new(opcode, Operand::JumpTarget(0)));
                    let unequal = out.len();
                    out.push(Instruction::jump(0));
                    return if *op == BinOp::Eq {
                        (vec![equal], vec![unequal])
                    } else {
                        (vec![unequal], vec![equal])
                    };
                }

                // Emit positive branch (branch-if-true to body)
                let opcode = Self::comparison_opcode(*op, lhs_type_hint);
                let true_pos = out.len();
                out.push(Instruction::new(opcode, Operand::JumpTarget(0)));

                // Emit unconditional branch (fallthrough to else/end)
                let false_pos = out.len();
                out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));

                (vec![true_pos], vec![false_pos])
            }

            Expr::LogicalOp {
                op,
                lhs,
                rhs,
                rhs_line,
            } => {
                match op {
                    LogicOp::And => {
                        // Short-circuit AND: if lhs is true continue to rhs, else → else/end
                        let (lhs_true, lhs_false) = self.compile_condition(lhs, out, locals);

                        // Patch lhs_true branches to rhs_start
                        let rhs_start = out.len();
                        for pos in &lhs_true {
                            out.patch_jump(*pos, rhs_start);
                        }

                        // Emit LineNumber for RHS if it starts on a different line.
                        // Writer deduplication handles same-line cases.
                        Self::emit_line(*rhs_line, out);
                        let (rhs_true, rhs_false) = self.compile_condition(rhs, out, locals);

                        // Combined: body reached only if rhs also true
                        // false paths: either lhs false OR rhs false
                        let mut false_branches = lhs_false;
                        false_branches.extend(rhs_false);
                        (rhs_true, false_branches)
                    }
                    LogicOp::Or => {
                        // Short-circuit OR: if lhs is true → body, else check rhs
                        let (lhs_true, mut lhs_false) = self.compile_condition(lhs, out, locals);
                        if lhs_false.last().copied() == Some(out.len() - 1) {
                            out.instructions.pop();
                            lhs_false.pop();
                        }

                        // Patch lhs_false branches to rhs_start
                        let rhs_start = out.len();
                        for pos in &lhs_false {
                            out.patch_jump(*pos, rhs_start);
                        }

                        // Emit LineNumber for RHS if it starts on a different line.
                        Self::emit_line(*rhs_line, out);
                        let (rhs_true, rhs_false) = self.compile_condition(rhs, out, locals);

                        // Combined: body reached if lhs true OR rhs true
                        let mut true_branches = lhs_true;
                        true_branches.extend(rhs_true);
                        (true_branches, rhs_false)
                    }
                }
            }

            // For any other expression, push value and 0, branch if value != 0 (true)
            _ => {
                self.compile_expr(condition, out, locals);

                let true_pos = out.len();
                out.push(Instruction::new(
                    Opcode::BranchIfTrue,
                    Operand::JumpTarget(0),
                ));

                let false_pos = out.len();
                out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));

                (vec![true_pos], vec![false_pos])
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_switch(
        &mut self,
        switch_type: &str,
        expr: &Expr,
        cases: &[SwitchCase],
        default: &Option<Vec<Statement>>,
        default_index: usize,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
    ) {
        self.compile_expr(expr, out, locals);
        // Parse switch type to get type hint for case value resolution.
        let case_type_hint =
            Type::from_name(switch_type.strip_prefix("switch_").unwrap_or(switch_type));

        // Emit SWITCH instruction (table to be filled in later)
        let switch_idx = out.len();
        let switch_tbl_idx = out.switch_tables.len() as u32;
        out.switch_tables.push(Box::default());
        out.push(Instruction::new(
            Opcode::Switch,
            Operand::SwitchTable(switch_tbl_idx),
        ));

        // Layout (matches reference compiler):
        //
        //   default_index == 0 (default appeared FIRST):
        //     [Switch]          ← on no-match, falls through to sw_pos+1 = default body
        //     [default body]    ← at sw_pos+1
        //     [Branch(end)]
        //     [case_0 body]     ← switch table points here
        //     [Branch(end)]
        //     ...
        //     [end_pos]
        //
        //   default_index > 0 (default appeared after some/all cases, or absent):
        //     [Switch]          ← on no-match, falls through to sw_pos+1 = Branch
        //     [Branch(to_default_or_end)]  ← at sw_pos+1
        //     [case_0 body]
        //     [Branch(end)]
        //     ...
        //     [default body]    ← emitted at source position among cases
        //     [Branch(end)]
        //     ...
        //     [end_pos]

        let mut end_jumps = Vec::new();
        // position of the no-match Branch (when default is not first)
        let default_first = default_index == 0 && default.is_some();

        let default_branch_pos = if cases.is_empty() && default.is_none() {
            // An empty switch only consumes its value: nothing follows it to skip.
            None
        } else if default_first {
            // Default body at sw_pos+1 (direct fall-through, no Branch needed at sw_pos+1)
            if let Some(default_stmts) = default {
                for s in default_stmts {
                    self.compile_statement(s, out, locals);
                }
                let jump_pos = out.len();
                out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));
                end_jumps.push(jump_pos);
            }
            None
        } else {
            // Branch at sw_pos+1 (to skip cases and reach default, or to end if no default)
            let pos = out.len();
            out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));
            Some(pos)
        };

        // Compile case bodies in source order, inserting default at its original position
        let mut case_positions: Vec<(Vec<i32>, usize)> = Vec::new();
        let mut default_body_pos = 0usize;

        for (i, case) in cases.iter().enumerate() {
            // If default appeared at this position (and wasn't first), emit it now
            if !default_first && i == default_index {
                default_body_pos = out.len();
                if let Some(default_stmts) = default {
                    for s in default_stmts {
                        self.compile_statement(s, out, locals);
                    }
                    let jump_pos = out.len();
                    out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));
                    end_jumps.push(jump_pos);
                }
            }

            let body_start = out.len();
            let mut values = Vec::new();
            for val in &case.values {
                if let Expr::IntLiteral(n) = val {
                    values.push(*n);
                } else if let Expr::BoolLiteral(value) = val {
                    values.push(i32::from(*value));
                } else if let Expr::NullLiteral = val {
                    values.push(-1);
                } else if let Expr::StringLiteral(name) = val {
                    if let Some(id) =
                        case_type_hint.and_then(|ty| self.registry.lookup_reference(name, ty))
                    {
                        values.push(id);
                    }
                } else if let Expr::ConstantVar(cname, _) = val {
                    // Resolve constant to integer for switch case value
                    if let Some(sym) = self.registry.constants.get(cname)
                        && let SymbolKind::Constant {
                            int_value: Some(value),
                            ..
                        } = &sym.kind
                    {
                        values.push(*value);
                    }
                } else if let Expr::Identifier(ident) = val {
                    // Component reference: interface:component → packed hash
                    let mut resolved = false;
                    if let Some((iface_name, comp_name)) = ident.split_once(':')
                        && let Some(packed) = self.registry.lookup_component(iface_name, comp_name)
                    {
                        values.push(packed);
                        resolved = true;
                    }
                    // Use switch type hint for type-aware resolution
                    if !resolved
                        && let Some(hint) = case_type_hint
                        && let Some(id) = self.registry.lookup_reference(ident, hint)
                    {
                        values.push(id);
                        resolved = true;
                    }
                    if !resolved {
                        if let Some(e) = self
                            .registry
                            .entity_ids
                            .get(ident.as_str())
                            .and_then(|en| en.primary)
                        {
                            values.push(e.id);
                        } else if let Some(sym) = self.registry.constants.get(ident.as_str())
                            && let SymbolKind::Constant {
                                int_value: Some(value),
                                ..
                            } = &sym.kind
                        {
                            values.push(*value);
                        }
                    }
                } else if let Expr::BinaryOp {
                    op: BinOp::Add,
                    lhs,
                    rhs,
                } = val
                {
                    // Handle entity names containing '+' (e.g. cheese+tom_batta)
                    if let (Expr::Identifier(lhs_name), Expr::Identifier(rhs_name)) =
                        (lhs.as_ref(), rhs.as_ref())
                    {
                        let combined = format!("{}+{}", lhs_name, rhs_name);
                        if let Some(hint) = case_type_hint {
                            if let Some(id) = self.registry.lookup_entity_id_typed(&combined, hint)
                            {
                                values.push(id);
                            }
                        } else if let Some(e) = self.registry.lookup_entity_id(&combined) {
                            values.push(e.id);
                        }
                    }
                } else if let Expr::CoordLiteral(v) = val {
                    values.push(*v);
                }
            }
            case_positions.push((values, body_start));

            for s in &case.body {
                self.compile_statement(s, out, locals);
            }

            if i + 1 < cases.len() || (default.is_some() && default_index == cases.len()) {
                let jump_pos = out.len();
                out.push(Instruction::new(Opcode::Branch, Operand::JumpTarget(0)));
                end_jumps.push(jump_pos);
            }
        }

        // If default appeared after ALL explicit cases (default_index == cases.len()), emit it now
        if !default_first && default_index >= cases.len() {
            default_body_pos = out.len();
            if let Some(default_stmts) = default {
                for s in default_stmts {
                    self.compile_statement(s, out, locals);
                }
            }
        }

        let end_pos = out.len();

        // Patch the no-match Branch (when default is not first)
        if let Some(dbp) = default_branch_pos {
            let default_target = if default.is_some() {
                default_body_pos
            } else {
                end_pos
            };
            out.patch_jump(dbp, default_target);
        }

        // Build the switch table with body positions
        let mut table = Vec::new();
        for (values, pos) in &case_positions {
            for &v in values {
                table.push((v, *pos));
            }
        }

        // Update the SWITCH instruction with the complete table
        if let Operand::SwitchTable(tbl_idx) = out.instructions[switch_idx].operand {
            out.switch_tables[tbl_idx as usize] = table.into_boxed_slice();
        }

        // Patch end-of-case jumps to end_pos
        for pos in end_jumps {
            out.patch_jump(pos, end_pos);
        }
    }

    fn compile_expr(&mut self, expr: &Expr, out: &mut CompiledScript, locals: &mut SymbolTable) {
        self.compile_expr_hinted(expr, out, locals, None);
    }

    fn compile_expr_hinted(
        &mut self,
        expr: &Expr,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
        type_hint: Option<Type>,
    ) {
        self.compile_expr_in_context(expr, out, locals, type_hint, false);
    }

    fn compile_expr_in_context(
        &mut self,
        expr: &Expr,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
        type_hint: Option<Type>,
        in_interpolation: bool,
    ) {
        let start = out.len();
        self.compile_expr_hinted_inner(expr, out, locals, type_hint, in_interpolation);
        self.trace_expression(expr, start, out, locals);
    }

    fn trace_expression(
        &mut self,
        expr: &Expr,
        start: usize,
        out: &CompiledScript,
        locals: &SymbolTable,
    ) {
        if self.trace.is_none() {
            return;
        }
        let (operation, signature) = match expr {
            Expr::CommandCall {
                name,
                args,
                call_line,
                ..
            } => {
                let server = hooks::server_call(self.registry, name, args, locals, *call_line)
                    .ok()
                    .flatten();
                let (name, args) = match &server {
                    Some(Expr::CommandCall { name, args, .. }) => (name, args),
                    _ => (name, args),
                };
                let name = name.trim_start_matches('.');
                let lowered = hooks::lower(self.registry, name, args, locals, *call_line)
                    .ok()
                    .flatten();
                let args = lowered.as_deref().unwrap_or(args);
                let symbol = self.registry.lookup_command(name).or_else(|| {
                    name.strip_suffix('*')
                        .and_then(|base| self.registry.lookup_command(&format!("{base}vararg")))
                });
                let signature = symbol.and_then(|symbol| {
                    let mut params = command_parameters(self.registry, name, args, locals);
                    let mut returns = command_returns(self.registry, name, args);
                    if self.registry.lookup_command(name).is_none()
                        && let SymbolKind::Command {
                            param_types,
                            return_types,
                            ..
                        } = &symbol.kind
                    {
                        params = param_types.clone();
                        returns = return_types.clone();
                    }
                    // An empty server signature accepts arbitrary arguments; it
                    // is not evidence that the VM command consumes no values.
                    if params.is_empty() && !args.is_empty() {
                        return None;
                    }
                    if let Some(fixed) = Self::command_variadic_info(name) {
                        if params.len() < fixed {
                            return None;
                        }
                        params.truncate(fixed);
                        params.extend(
                            args.iter()
                                .skip(fixed)
                                .flat_map(|arg| expression_types(arg, self.registry, locals)),
                        );
                        params.push(Type::String);
                    }
                    if matches!(name, "db_find" | "db_find_refine") {
                        params.push(Type::Int);
                    }
                    if params
                        .iter()
                        .chain(&returns)
                        .any(|ty| matches!(ty, Type::Any | Type::Error))
                    {
                        return None;
                    }
                    Some((params, returns))
                });
                (
                    (!name.starts_with("__")).then_some(Opcode::Command),
                    signature,
                )
            }
            Expr::Identifier(name) => {
                let Some(symbol) = self.registry.lookup_command(name.trim_start_matches('.'))
                else {
                    return;
                };
                let SymbolKind::Command {
                    param_types,
                    return_types,
                    ..
                } = &symbol.kind
                else {
                    return;
                };
                if !out
                    .instructions
                    .last()
                    .is_some_and(|i| i.opcode == Opcode::Command)
                {
                    return;
                }
                (
                    Some(Opcode::Command),
                    Some((param_types.clone(), return_types.clone())),
                )
            }
            Expr::ProcCall { name, .. } | Expr::JumpCall { name, .. } => {
                let jump = matches!(expr, Expr::JumpCall { .. });
                let symbol = self
                    .registry
                    .lookup_script_by_trigger(if jump { "label" } else { "proc" }, name)
                    .or_else(|| {
                        (!jump)
                            .then(|| self.registry.lookup_script_by_trigger("clientscript", name))
                            .flatten()
                    });
                let signature = symbol.and_then(|symbol| match &symbol.kind {
                    SymbolKind::Script {
                        param_types,
                        return_types,
                        ..
                    } => Some((
                        param_types.clone(),
                        if jump {
                            Vec::new()
                        } else {
                            return_types.clone()
                        },
                    )),
                    _ => None,
                });
                (
                    Some(if jump {
                        Opcode::JumpWithParams
                    } else {
                        Opcode::GosubWithParams
                    }),
                    signature,
                )
            }
            _ => return,
        };
        let operation = out
            .instructions
            .len()
            .checked_sub(1)
            .filter(|&pc| pc >= start && Some(out.instructions[pc].opcode) == operation);
        self.trace.as_mut().unwrap().push(ExpressionTrace {
            expression: expr as *const Expr as usize,
            instructions: start..out.len(),
            operation,
            signature,
        });
    }

    fn compile_expr_hinted_inner(
        &mut self,
        expr: &Expr,
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
        type_hint: Option<Type>,
        in_interpolation: bool,
    ) {
        match expr {
            Expr::IntLiteral(n) => {
                out.push(Instruction::push_int(*n));
            }

            Expr::LongLiteral(n) => {
                out.push(Instruction::push_long(*n));
            }

            Expr::StringLiteral(s) => {
                if let Some(h) = type_hint
                    && h.base_type() == BaseVarType::Integer
                    && h != Type::Int
                    && h != Type::Boolean
                {
                    if let Some(id) = self.registry.lookup_reference(s, h) {
                        out.push(Instruction::push_int(id));
                        return;
                    }
                    if let Some(e) = self.registry.lookup_entity_id(s) {
                        out.push(Instruction::push_int(e.id));
                        return;
                    }
                }
                out.push_string(s.clone());
            }

            Expr::BoolLiteral(b) => {
                out.push(Instruction::push_int(if *b { 1 } else { 0 }));
            }

            Expr::NullLiteral => {
                // For string-typed parameters, null is the string "null".
                // For all other types, null is integer -1.
                if matches!(type_hint, Some(Type::String)) {
                    out.push_string("null".to_string());
                } else if type_hint.is_some_and(|ty| ty.base_type() == BaseVarType::Long) {
                    out.push(Instruction::push_long(-1));
                } else {
                    out.push(Instruction::push_int(-1));
                }
            }

            Expr::CharLiteral(c) => {
                out.push(Instruction::push_int(*c as i32));
            }

            Expr::CoordLiteral(c) => {
                out.push(Instruction::push_int(*c));
            }

            Expr::LocalVar(name, _var_line) => {
                if let Some(sym) = locals.lookup(name) {
                    let (slot, base) = match &sym.kind {
                        SymbolKind::LocalVar { var_type, slot, .. } => {
                            (*slot, var_type.base_type())
                        }
                        SymbolKind::ScriptParam { param_type, slot } => {
                            (*slot, param_type.base_type())
                        }
                        _ => (0, BaseVarType::Integer),
                    };
                    let opcode = match base {
                        BaseVarType::Integer => Opcode::PushIntLocal,
                        BaseVarType::String => Opcode::PushStringLocal,
                        BaseVarType::Long => Opcode::PushLongLocal,
                    };
                    out.push(Instruction::new(opcode, Operand::Int(slot)));
                } else {
                    // Variable not found - push 0 as fallback
                    out.push(Instruction::push_int(0));
                }
            }

            Expr::GameVar(name, _var_line) => {
                // Dot-prefixed game vars (e.g. .%tradepartner) address secondary entity.
                // Encoding: (1 << 16) | var_id in the operand.
                let (lookup_name, secondary) = if let Some(stripped) = name.strip_prefix('.') {
                    (stripped, true)
                } else {
                    (name.as_str(), false)
                };
                if let Some(sym) = self.registry.lookup_game_var(lookup_name).cloned()
                    && let SymbolKind::GameVar {
                        var_id, category, ..
                    } = &sym.kind
                {
                    let opcode = Opcode::push_var(category);
                    let encoded_id = if secondary {
                        (1 << 16) | *var_id
                    } else {
                        *var_id
                    };
                    out.push(Instruction::new(opcode, Operand::Int(encoded_id)));
                }
            }

            Expr::ConstantVar(name, const_line) => {
                if let Some((_, _, id)) = self.registry.constant_reference(name, type_hint) {
                    out.push(Instruction::push_int(id));
                    return;
                }
                if let Some(sym) = self.registry.lookup_constant(name).cloned()
                    && let SymbolKind::Constant {
                        int_value,
                        string_value,
                        ..
                    } = &sym.kind
                {
                    if let Some(v) = int_value {
                        out.push(Instruction::push_int(*v));
                    } else if let Some(s) = string_value {
                        // String constants: emit line - 1 to match Java compiler.
                        // The Java type checker resolves ^constant to a StringLiteral
                        // with NodeSourceLocation(line - 1, col - 1), converting from
                        // 1-based ANTLR lines to a 0-based offset. Integer constants
                        // are re-parsed via ANTLR with the offset, so they keep the
                        // original line (1 + (line-1) = line).
                        if *const_line > 0 {
                            Self::emit_line(*const_line - 1, out);
                        }
                        out.push_string(s.clone());
                    }
                }
            }

            Expr::Identifier(name) => {
                // Component reference: interface_name:component_name → (iface_id << 16) | comp_id
                if let Some((iface_name, comp_name)) = name.split_once(':')
                    && let Some(packed) = self.registry.lookup_component(iface_name, comp_name)
                {
                    out.push(Instruction::push_int(packed));
                    return;
                }

                // Resolution order: entity IDs (stat/npc/loc/etc.) > constants (.constant)
                // > commands > game vars > script IDs > fallback -1.
                // This matches Java: plain identifiers use entity IDs, not .constant overrides.
                //
                // When a type hint is available (propagated from the enclosing command call's
                // parameter types), prefer the type-specific entity ID. This handles cases where
                // the same name exists in multiple pack files (e.g. `smokepuff` in both synth.pack
                // and spotanim.pack) — the correct ID is chosen based on the expected parameter type.
                //
                // Script reference type hints (proc, label, queue, etc.) bypass entity IDs and
                // go directly to trigger-specific script ID lookup.
                if let Some(hint) = type_hint {
                    let trigger_opt: Option<&'static str> = match hint {
                        Type::Proc => Some("proc"),
                        Type::ClientScript => Some("clientscript"),
                        Type::Label => Some("label"),
                        Type::Queue => Some("queue"),
                        Type::SoftTimer => Some("softtimer"),
                        Type::Timer => Some("timer"),
                        Type::Walktrigger => Some("walktrigger"),
                        Type::ControllerQueue => Some("controller_queue"),
                        Type::NpcQueue => Some("npc_queue"),
                        _ => None,
                    };
                    if let Some(trigger) = trigger_opt {
                        let script_id = self
                            .registry
                            .script_id_for_trigger(trigger, name)
                            .or_else(|| self.registry.proc_script_id(name))
                            .or_else(|| self.registry.script_id(name))
                            .unwrap_or(-1);
                        out.push(Instruction::push_int(script_id));
                        return;
                    }
                    if let Some(id) = self.registry.lookup_reference(name, hint) {
                        out.push(Instruction::push_int(id));
                        return;
                    }
                }
                if let Some(e) = self.registry.lookup_entity_id(name)
                    && !self.registry.command_fills(name, type_hint)
                {
                    // Param entities should NOT shadow type name identifiers unless
                    // we have a Param-typed hint. This allows "namedobj" etc. to resolve
                    // to their type chars in enum(int, namedobj, ...) contexts.
                    let skip_for_type_char = e.const_type == Type::Param
                        && type_hint != Some(Type::Param)
                        && self.registry.type_chars.contains_key(name);
                    if !skip_for_type_char {
                        // Entity ids are always integer ids (string_value is never set).
                        out.push(Instruction::push_int(e.id));
                        // If skip_for_type_char, fall through to commands/type_chars below
                        return;
                    }
                }
                // NOTE: a bare trigger/command NAME used as an int literal (the
                // test harness's `test_op(oploc1, ...)` / `wait_for(mes, ...)`)
                // is resolved at the *call site* of those specific commands (see
                // `try_emit_test_command_id_arg`), NOT here. Resolving it here
                // (for any int-hinted identifier) shadowed real commands that
                // share a trigger's name — notably `if_close`, both the close
                // command (opcode 2033) and the `[if_close,...]` trigger (byte
                // 148) — so a bare `if_close` statement compiled to
                // `push_int(148)` and the close was silently dropped.
                // Note: we fall through here only if entity lookup found a Param-type entity
                // that should be overridden by a type_char, or if entity lookup returned None.
                if let Some(sym) = self.registry.lookup_constant(name).cloned() {
                    if let SymbolKind::Constant {
                        int_value,
                        string_value,
                        ..
                    } = &sym.kind
                    {
                        if let Some(v) = int_value {
                            out.push(Instruction::push_int(*v));
                        } else if let Some(s) = string_value {
                            out.push_string(s.clone());
                        }
                    }
                } else {
                    let (lookup, idx) = if let Some(stripped) = name.strip_prefix('.') {
                        (stripped, 1u8)
                    } else {
                        (name.as_str(), 0u8)
                    };
                    let resolved = if let Some(sym) = self.registry.lookup_command(lookup).cloned()
                    {
                        if let SymbolKind::Command { opcode, .. } = &sym.kind {
                            let encoded = opcode | ((idx as i32) << 16);
                            out.push(Instruction::new(Opcode::Command, Operand::Int(encoded)));
                        }
                        true
                    } else {
                        false
                    };
                    if !resolved {
                        if let Some(sym) = self.registry.lookup_game_var(name).cloned()
                            && let SymbolKind::GameVar {
                                var_id, category, ..
                            } = &sym.kind
                        {
                            let push_op = Opcode::push_var(category);
                            out.push(Instruction::new(push_op, Operand::Int(*var_id)));
                        } else if let Some(&type_char) = self.registry.type_chars.get(name) {
                            out.push(Instruction::push_int(type_char));
                        } else if let Some(script_id) = self
                            .registry
                            .proc_script_id(name)
                            .or_else(|| self.registry.script_id(name))
                        {
                            out.push(Instruction::push_int(script_id));
                        } else if in_interpolation {
                            // FR emits unresolved bare interpolation names as text
                            // without the surrounding angle brackets.
                            out.push_string(name.clone());
                        } else {
                            out.push(Instruction::push_int(-1));
                        }
                    }
                }
            }

            Expr::ArrayAccess { name, index } => {
                // Push index
                self.compile_expr(index, out, locals);

                // Push array element
                if let Some(sym) = locals.lookup(name) {
                    let slot = match &sym.kind {
                        SymbolKind::LocalVar { slot, .. } => *slot,
                        _ => 0,
                    };
                    out.push(Instruction::new(Opcode::PushArrayInt, Operand::Int(slot)));
                }
            }

            Expr::BinaryOp { op, lhs, rhs } => {
                // Handle entity names that contain '+' (e.g. "cheese+tom_batta").
                // The parser splits these into BinaryOp::Add, but they should resolve
                // as a single entity identifier.
                if matches!(op, BinOp::Add)
                    && let (Expr::Identifier(lhs_name), Expr::Identifier(rhs_name)) =
                        (lhs.as_ref(), rhs.as_ref())
                {
                    let combined = format!("{}+{}", lhs_name, rhs_name);
                    if let Some(e) = self.registry.lookup_entity_id(&combined) {
                        out.push(Instruction::push_int(e.id));
                        return;
                    }
                }

                // For comparisons, infer the type of lhs to use as a hint for rhs.
                // This allows e.g. `$struct = blamish_oil` to correctly resolve
                // `blamish_oil` from struct.pack rather than a higher-priority pack.
                let lhs_type_hint = match op {
                    BinOp::Eq
                    | BinOp::NotEq
                    | BinOp::Lt
                    | BinOp::Gt
                    | BinOp::LtEq
                    | BinOp::GtEq => self.infer_type(lhs, locals),
                    _ => None,
                };
                self.compile_expr(lhs, out, locals);
                self.compile_expr_hinted(rhs, out, locals, lhs_type_hint);

                let opcode = match op {
                    BinOp::Add => Opcode::Add,
                    BinOp::Sub => Opcode::Sub,
                    BinOp::Mul => Opcode::Multiply,
                    BinOp::Div => Opcode::Divide,
                    BinOp::Mod => Opcode::Modulo,
                    BinOp::BitAnd => Opcode::And,
                    BinOp::BitOr => Opcode::Or,
                    BinOp::Eq => {
                        Self::emit_comparison_value(
                            Self::comparison_opcode(*op, lhs_type_hint),
                            0,
                            1,
                            out,
                        );
                        return;
                    }
                    BinOp::NotEq => {
                        Self::emit_comparison_value(
                            Self::comparison_opcode(BinOp::Eq, lhs_type_hint),
                            1,
                            0,
                            out,
                        );
                        return;
                    }
                    BinOp::Lt => {
                        Self::emit_comparison_value(
                            Self::comparison_opcode(*op, lhs_type_hint),
                            0,
                            1,
                            out,
                        );
                        return;
                    }
                    BinOp::Gt => {
                        Self::emit_comparison_value(
                            Self::comparison_opcode(*op, lhs_type_hint),
                            0,
                            1,
                            out,
                        );
                        return;
                    }
                    BinOp::LtEq => {
                        Self::emit_comparison_value(
                            Self::comparison_opcode(*op, lhs_type_hint),
                            0,
                            1,
                            out,
                        );
                        return;
                    }
                    BinOp::GtEq => {
                        Self::emit_comparison_value(
                            Self::comparison_opcode(*op, lhs_type_hint),
                            0,
                            1,
                            out,
                        );
                        return;
                    }
                };
                self.emit_arithmetic(opcode, out);
            }

            Expr::LogicalOp { op, lhs, rhs, .. } => {
                self.compile_expr(lhs, out, locals);
                self.compile_expr(rhs, out, locals);
                match op {
                    LogicOp::And => self.emit_arithmetic(Opcode::And, out),
                    LogicOp::Or => self.emit_arithmetic(Opcode::Or, out),
                }
            }

            Expr::Calc(inner) => {
                self.compile_expr(inner, out, locals);
            }

            Expr::CommandCall {
                name,
                args,
                arg_lines,
                call_line,
            } => {
                let call = match hooks::server_call(self.registry, name, args, locals, *call_line) {
                    Ok(call) => call,
                    Err(error) => {
                        self.errors.push(error);
                        return;
                    }
                };
                let (name, args, arg_lines, call_line) = match &call {
                    Some(Expr::CommandCall {
                        name,
                        args,
                        arg_lines,
                        call_line,
                    }) => (name, args, arg_lines, call_line),
                    _ => (name, args, arg_lines, call_line),
                };
                if self.compile_intrinsic(name, args, out, locals) {
                    return;
                }
                // Dot-prefixed commands address the secondary active entity (operand = 1).
                let (lookup_name, cmd_index) = if let Some(stripped) = name.strip_prefix('.') {
                    (stripped, 1u8)
                } else {
                    (name.as_str(), 0u8)
                };

                let lowered =
                    match hooks::lower(self.registry, lookup_name, args, locals, *call_line) {
                        Ok(args) => args,
                        Err(error) => {
                            self.errors.push(error);
                            return;
                        }
                    };
                let args = lowered.as_deref().unwrap_or(args);
                let hints = command_hints(self.registry, lookup_name, args, locals);

                // Commands that take a script reference as their first argument and
                // variadic extra arguments (described by a type-string pushed after them).
                let script_trigger = Self::command_script_trigger(lookup_name);
                let variadic_info = Self::command_variadic_info(lookup_name);

                // Compile arguments, with special handling for the script-name first arg.
                let mut order = (0..args.len()).collect::<Vec<_>>();
                if self.registry.component_first_command(lookup_name) && !order.is_empty() {
                    order.rotate_left(1);
                }
                for i in order {
                    let arg = &args[i];
                    // Emit LineNumber before each arg to track multi-line calls.
                    if let Some(&al) = arg_lines.get(i)
                        && al > 0
                    {
                        Self::emit_line(al, out);
                    }
                    if i == 0
                        && let Some(trigger) = script_trigger
                    {
                        // First arg is a script name identifier: resolve to trigger-specific ID.
                        if let Expr::Identifier(script_name) = arg {
                            let script_id = self
                                .registry
                                .script_id_for_trigger(trigger, script_name)
                                .or_else(|| self.registry.proc_script_id(script_name))
                                .or_else(|| self.registry.script_id(script_name))
                                .unwrap_or(-1);
                            out.push(Instruction::push_int(script_id));
                            continue;
                        }
                    }
                    // For 'enum' command, args 0 and 1 are input/output type chars.
                    // Resolve plain identifiers as type chars before falling through to commands.
                    if takes_type_keyword(self.registry, lookup_name, i)
                        && let Expr::Identifier(n) = arg
                        && let Some(&tc) = self.registry.type_chars.get(n.as_str())
                    {
                        out.push(Instruction::push_int(tc));
                        continue;
                    }
                    let hint = hints.get(i).copied().flatten();
                    if self.try_emit_test_command_id_arg(lookup_name, arg, hint, out) {
                        continue;
                    }
                    self.compile_expr_hinted(arg, out, locals, hint);
                }

                // Push the variadic type-descriptor string for commands that support it.
                if let Some(fixed_arg_count) = variadic_info {
                    let variadic_args = if args.len() > fixed_arg_count {
                        &args[fixed_arg_count..]
                    } else {
                        &[]
                    };
                    let type_desc: String = variadic_args
                        .iter()
                        .map(|arg| self.infer_type_char(arg, locals))
                        .collect();
                    out.push_string(type_desc);
                }

                // db_find needs an implicit extra push_int argument: the Java BaseVarType
                // ordinal of the column's first field type (INT=0, LONG=1, STRING=2).
                if lookup_name == "db_find" || lookup_name == "db_find_refine" {
                    let base_type_ordinal = if let Some(Expr::Identifier(col_name)) = args.first() {
                        self.registry
                            .dbcolumn_types
                            .get(col_name.as_str())
                            .and_then(|types| types.first())
                            .map(|t| match t.base_type() {
                                crate::types::BaseVarType::Integer => 0,
                                crate::types::BaseVarType::Long => 1,
                                crate::types::BaseVarType::String => 2,
                            })
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    out.push(Instruction::push_int(base_type_ordinal));
                }

                // Re-emit the call expression's line before the final command instruction.
                // The reference compiler does lineInstruction(expr) after visiting args.
                if *call_line > 0 {
                    Self::emit_line(*call_line, out);
                }

                // Look up command opcode and emit.
                // For variadic variants (name*), also check the "namevararg" form
                // used in command.pack.
                let cmd_sym = self
                    .registry
                    .lookup_command(lookup_name)
                    .or_else(|| {
                        lookup_name.strip_suffix('*').and_then(|base| {
                            let vararg_name = format!("{}vararg", base);
                            self.registry.lookup_command(&vararg_name)
                        })
                    })
                    .cloned();
                if let Some(sym) = cmd_sym {
                    if let SymbolKind::Command { opcode, .. } = &sym.kind {
                        let encoded = (*opcode) | ((cmd_index as i32) << 16);
                        out.push(Instruction::new(Opcode::Command, Operand::Int(encoded)));
                    }
                } else {
                    let cmd_name_idx = out.intern_str(name.to_string());
                    out.push(Instruction::new(
                        Opcode::Command,
                        Operand::Str(cmd_name_idx),
                    ));
                }

                // Note: db_find and db_find_refine do NOT push a count value.
                // Only db_find_with_count and db_find_refine_with_count push a count.
            }

            Expr::ProcCall {
                name,
                args,
                arg_lines,
                call_line,
            } => {
                let hints = proc_hints(self.registry, name, args, locals);
                for (i, arg) in args.iter().enumerate() {
                    if let Some(&al) = arg_lines.get(i)
                        && al > 0
                    {
                        Self::emit_line(al, out);
                    }
                    let hint = hints.get(i).copied().flatten();
                    self.compile_expr_hinted(arg, out, locals, hint);
                }

                // Re-emit call expression's line before final gosub.
                if *call_line > 0 {
                    Self::emit_line(*call_line, out);
                }

                // `~name(...)` resolves ONLY against `[proc,name]` — matching
                // RuneScriptTS. A silent fallback to any script with this name
                // (debugproc / label / timer) lets `~foo` bind to an unrelated
                // trigger; if that trigger's body also calls `~foo`, you get
                // infinite recursion at runtime. The type checker emits an
                // error diagnostic for unresolved procs, so `-1` here only
                // fires in paths that already produced an error.
                let script_id = self
                    .registry
                    .proc_script_id(name)
                    .or_else(|| self.registry.script_id_for_trigger("clientscript", name))
                    .unwrap_or(-1);
                out.push(Instruction::gosub_with_params(script_id));
            }

            Expr::JumpCall {
                name,
                args,
                arg_lines,
                call_line,
            } => {
                // Get parameter types from target label for type-aware arg compilation
                let param_types: Vec<Type> = self
                    .registry
                    .lookup_script(name)
                    .and_then(|sym| {
                        if let SymbolKind::Script { param_types, .. } = &sym.kind {
                            Some(param_types.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default();
                for (i, arg) in args.iter().enumerate() {
                    if let Some(&al) = arg_lines.get(i)
                        && al > 0
                    {
                        Self::emit_line(al, out);
                    }
                    let hint = param_types.get(i).copied();
                    self.compile_expr_hinted(arg, out, locals, hint);
                }
                // Re-emit call expression's line before final jump.
                if *call_line > 0 {
                    Self::emit_line(*call_line, out);
                }

                let script_id = self
                    .registry
                    .label_script_id(name)
                    .or_else(|| self.registry.script_id(name))
                    .unwrap_or(-1);
                out.push(Instruction::new(
                    Opcode::JumpWithParams,
                    Operand::Int(script_id),
                ));
            }

            Expr::JoinedString { parts } => {
                let mut count = 0u32;
                for part in parts {
                    match part {
                        StringPart::Literal(s) => {
                            out.push_string(s.clone());
                            count += 1;
                        }
                        StringPart::Expr(e) => {
                            self.compile_expr_in_context(e, out, locals, None, true);
                            count += 1;
                        }
                    }
                }
                if count != 1 {
                    out.push(Instruction::join_string(count));
                }
            }

            Expr::Tuple(values) => {
                for value in values {
                    self.compile_expr(value, out, locals);
                }
            }
            Expr::MultiAssign(..) => {
                // Multi-assign targets handled at statement level; no-op as expression
            }
        }
    }

    fn comparison_opcode(op: BinOp, ty: Option<Type>) -> Opcode {
        match (op, ty.is_some_and(|ty| ty.base_type() == BaseVarType::Long)) {
            (BinOp::Eq, false) => Opcode::BranchEquals,
            (BinOp::Eq, true) => Opcode::LongBranchEquals,
            (BinOp::NotEq, false) => Opcode::BranchNot,
            (BinOp::NotEq, true) => Opcode::LongBranchNot,
            (BinOp::Lt, false) => Opcode::BranchLessThan,
            (BinOp::Lt, true) => Opcode::LongBranchLessThan,
            (BinOp::Gt, false) => Opcode::BranchGreaterThan,
            (BinOp::Gt, true) => Opcode::LongBranchGreaterThan,
            (BinOp::LtEq, false) => Opcode::BranchLessThanOrEquals,
            (BinOp::LtEq, true) => Opcode::LongBranchLessThanOrEquals,
            (BinOp::GtEq, false) => Opcode::BranchGreaterThanOrEquals,
            (BinOp::GtEq, true) => Opcode::LongBranchGreaterThanOrEquals,
            _ => Opcode::BranchNot,
        }
    }

    fn compile_intrinsic(
        &mut self,
        name: &str,
        args: &[Expr],
        out: &mut CompiledScript,
        locals: &mut SymbolTable,
    ) -> bool {
        match (name, args) {
            ("__label", [Expr::Identifier(label)]) => {
                if self.labels.insert(label.clone(), out.len()).is_some() {
                    self.errors.push(format!("Duplicate label {label}"));
                }
            }
            ("__jump", [Expr::Identifier(label)]) => {
                self.label_jumps.push((out.len(), label.clone()));
                out.push(Instruction::jump(0));
            }
            ("__branch", [Expr::Identifier(code), Expr::Identifier(label), values @ ..]) => {
                let Some(opcode) = Opcode::core(code).filter(|opcode| {
                    matches!(
                        opcode,
                        Opcode::BranchNot
                            | Opcode::BranchEquals
                            | Opcode::BranchLessThan
                            | Opcode::BranchGreaterThan
                            | Opcode::BranchLessThanOrEquals
                            | Opcode::BranchGreaterThanOrEquals
                            | Opcode::LongBranchNot
                            | Opcode::LongBranchEquals
                            | Opcode::LongBranchLessThan
                            | Opcode::LongBranchGreaterThan
                            | Opcode::LongBranchLessThanOrEquals
                            | Opcode::LongBranchGreaterThanOrEquals
                            | Opcode::BranchIfTrue
                            | Opcode::BranchIfFalse
                    )
                }) else {
                    self.errors.push(format!("Invalid branch {code}"));
                    return true;
                };
                for value in values {
                    self.compile_expr(value, out, locals);
                }
                self.label_jumps.push((out.len(), label.clone()));
                out.push(Instruction::new(opcode, Operand::JumpTarget(0)));
            }
            ("__switch", [value, cases @ ..]) => {
                self.compile_expr(value, out, locals);
                let index = out.switch_tables.len();
                let mut table = Vec::new();
                if cases.len() % 2 != 0 {
                    self.errors.push("Expected switch key/label pairs".into());
                }
                for pair in cases.as_chunks::<2>().0 {
                    if let [Expr::IntLiteral(key), Expr::Identifier(label)] = pair {
                        self.label_switches
                            .push((index, table.len(), label.clone()));
                        table.push((*key, 0));
                    } else {
                        self.errors.push("Invalid switch key/label".into());
                    }
                }
                out.switch_tables.push(table.into_boxed_slice());
                out.push(Instruction::new(
                    Opcode::Switch,
                    Operand::SwitchTable(index as u32),
                ));
            }
            ("__opcode", [Expr::Identifier(name), Expr::IntLiteral(value)]) => {
                if let Some(opcode) = Opcode::core(name) {
                    out.push(Instruction::new(opcode, Operand::Int(*value)));
                } else {
                    self.errors.push(format!("Unknown instruction {name}"));
                }
            }
            ("__opcode", [Expr::IntLiteral(code), Expr::IntLiteral(value)]) => {
                if !(0..=65535).contains(code) {
                    self.errors
                        .push(format!("Invalid integer instruction {code}"));
                } else {
                    out.push(Instruction::new(
                        Opcode::Raw,
                        Operand::Long(((*code as i64) << 32) | *value as u32 as i64),
                    ));
                }
            }
            ("__push", values) => {
                for value in values {
                    self.compile_expr(value, out, locals);
                }
            }
            ("__pop_int" | "__pop_string" | "__pop_long", []) => {}
            ("__join", values) => {
                for value in values {
                    self.compile_expr(value, out, locals);
                }
                out.push(Instruction::join_string(values.len() as u32));
            }
            ("__get_array", [Expr::IntLiteral(id), index]) => {
                self.compile_expr(index, out, locals);
                out.push(Instruction::new(Opcode::PushArrayInt, Operand::Int(*id)));
            }
            ("__set_array", [Expr::IntLiteral(id), index, value]) => {
                self.compile_expr(index, out, locals);
                self.compile_expr(value, out, locals);
                out.push(Instruction::new(Opcode::PopArrayInt, Operand::Int(*id)));
            }
            ("__define_array", [Expr::IntLiteral(id), Expr::IntLiteral(kind), size]) => {
                self.compile_expr(size, out, locals);
                out.push(Instruction::new(
                    Opcode::DefineArray,
                    Operand::ArrayDef(*id, *kind as u8),
                ));
            }
            _ if name.starts_with("__") => {
                self.errors.push(format!("Invalid intrinsic {name}"));
            }
            _ => return false,
        }
        true
    }

    fn compile_store(&mut self, target: &Expr, out: &mut CompiledScript, locals: &mut SymbolTable) {
        match target {
            Expr::LocalVar(name, _var_line) => {
                if let Some(sym) = locals.lookup(name) {
                    let (slot, base) = match &sym.kind {
                        SymbolKind::LocalVar { var_type, slot, .. } => {
                            (*slot, var_type.base_type())
                        }
                        SymbolKind::ScriptParam { param_type, slot } => {
                            (*slot, param_type.base_type())
                        }
                        _ => (0, BaseVarType::Integer),
                    };
                    let opcode = match base {
                        BaseVarType::Integer => Opcode::PopIntLocal,
                        BaseVarType::String => Opcode::PopStringLocal,
                        BaseVarType::Long => Opcode::PopLongLocal,
                    };
                    out.push(Instruction::new(opcode, Operand::Int(slot)));
                }
            }

            Expr::GameVar(name, _var_line) => {
                // Dot-prefixed game vars (e.g. .%tradepartner) address secondary entity.
                // Encoding: (1 << 16) | var_id in the operand.
                let (lookup_name, secondary) = if let Some(stripped) = name.strip_prefix('.') {
                    (stripped, true)
                } else {
                    (name.as_str(), false)
                };
                if let Some(sym) = self.registry.lookup_game_var(lookup_name).cloned()
                    && let SymbolKind::GameVar {
                        var_id, category, ..
                    } = &sym.kind
                {
                    let opcode = Opcode::pop_var(category);
                    let encoded_id = if secondary {
                        (1 << 16) | *var_id
                    } else {
                        *var_id
                    };
                    out.push(Instruction::new(opcode, Operand::Int(encoded_id)));
                }
            }

            Expr::ArrayAccess { name, index } => {
                // For array store: push index, then value is already on stack
                self.compile_expr(index, out, locals);
                if let Some(sym) = locals.lookup(name) {
                    let slot = match &sym.kind {
                        SymbolKind::LocalVar { slot, .. } => *slot,
                        _ => 0,
                    };
                    out.push(Instruction::new(Opcode::PopArrayInt, Operand::Int(slot)));
                }
            }

            Expr::MultiAssign(targets, target_lines) => {
                // Multi-return: pop return values in reverse order (last target = top of stack)
                for (i, target) in targets.iter().enumerate().rev() {
                    // Emit LineNumber for each target's source line
                    if let Some(&tl) = target_lines.get(i)
                        && tl > 0
                    {
                        Self::emit_line(tl, out);
                    }
                    self.compile_store(target, out, locals);
                }
            }

            _ => {
                // Invalid store target - should be caught by type checker
            }
        }
    }

    /// Returns the trigger type for commands whose first argument is a script name.
    pub(crate) fn command_script_trigger(cmd_name: &str) -> Option<&'static str> {
        match cmd_name {
            "queue" | "queue*" | "longqueue" | "longqueue*" | "strongqueue" | "strongqueue*"
            | "weakqueue" | "weakqueue*" | "clearqueue" => Some("queue"),
            "softtimer" | "softtimer*" => Some("softtimer"),
            "settimer" | "settimer*" | "cleartimer" => Some("timer"),
            "walktrigger" => Some("walktrigger"),
            "controller_queue*" => Some("controller_queue"),
            "npc_queue*" => Some("npc_queue"),
            _ => None,
        }
    }

    /// Number of fixed (non-variadic) arguments for commands that push a type descriptor.
    /// Returns None for commands that don't use a type descriptor at all.
    pub(crate) fn command_variadic_info(cmd_name: &str) -> Option<usize> {
        match cmd_name {
            // queue/strongqueue/weakqueue have separate * variants (different opcodes)
            "queue*" | "strongqueue*" | "weakqueue*" | "controller_queue*" | "npc_queue*" => {
                Some(2)
            }
            "longqueue*" => Some(3),
            // settimer/softtimer are always variadic (no separate * variant)
            "settimer" | "softtimer" => Some(2),
            // runclientscript* has 1 fixed arg (script_id) + variadic params
            "runclientscript*" => Some(1),
            _ => None,
        }
    }

    /// Infer the RS2 type character for an expression (used for variadic type descriptors).
    fn infer_type_char(&self, expr: &Expr, locals: &SymbolTable) -> char {
        match expr {
            Expr::StringLiteral(_) | Expr::JoinedString { .. } => 's',
            Expr::LongLiteral(_) => 'l',
            Expr::CoordLiteral(_) => 'c',
            Expr::IntLiteral(_) | Expr::BoolLiteral(_) | Expr::CharLiteral(_) => 'i',
            Expr::LocalVar(name, _) | Expr::ArrayAccess { name, .. } => {
                if let Some(sym) = locals.lookup(name) {
                    match &sym.kind {
                        SymbolKind::LocalVar { var_type, .. } => self.type_to_type_char(*var_type),
                        SymbolKind::ScriptParam { param_type, .. } => {
                            self.type_to_type_char(*param_type)
                        }
                        _ => 'i',
                    }
                } else {
                    'i'
                }
            }
            Expr::GameVar(name, _var_line) => {
                if let Some(sym) = self.registry.lookup_game_var(name)
                    && let SymbolKind::GameVar { var_type, .. } = &sym.kind
                {
                    return self.type_to_type_char(*var_type);
                }
                'i'
            }
            Expr::CommandCall { name, args, .. } => command_returns(self.registry, name, args)
                .first()
                .map_or_else(
                    || Self::known_command_type_char(name.trim_start_matches('.')),
                    |ty| self.type_to_type_char(*ty),
                ),
            Expr::ProcCall { name, .. } => {
                if let Some(sym) = self.registry.lookup_script(name)
                    && let SymbolKind::Script { return_types, .. } = &sym.kind
                    && let Some(rt) = return_types.first()
                {
                    return self.type_to_type_char(*rt);
                }
                'i'
            }
            Expr::Identifier(name) => {
                // Bare identifier (no parens) - might be a zero-arg command like `uid`
                let lookup = name.trim_start_matches('.');
                if let Some(sym) = self.registry.lookup_command(lookup)
                    && let SymbolKind::Command { return_types, .. } = &sym.kind
                    && let Some(rt) = return_types.first()
                {
                    return self.type_to_type_char(*rt);
                }
                Self::known_command_type_char(lookup)
            }
            Expr::ConstantVar(name, _) => {
                if let Some((_, ty, _)) = self.registry.constant_reference(name, None) {
                    return self.type_to_type_char(ty);
                }
                if let Some(sym) = self.registry.lookup_constant(name)
                    && let SymbolKind::Constant { const_type, .. } = &sym.kind
                {
                    return self.type_to_type_char(*const_type);
                }
                'i'
            }
            Expr::BinaryOp { .. } | Expr::Calc(_) => 'i',
            Expr::NullLiteral => 'i',
            _ => 'i',
        }
    }

    /// Infer the type of an assignment target (lvalue) for type-hinted value compilation.
    fn infer_target_type(&self, target: &Expr, locals: &SymbolTable) -> Option<Type> {
        match target {
            Expr::LocalVar(name, _) | Expr::ArrayAccess { name, .. } => {
                if let Some(sym) = locals.lookup(name) {
                    match &sym.kind {
                        SymbolKind::LocalVar { var_type, .. } => Some(*var_type),
                        SymbolKind::ScriptParam { param_type, .. } => Some(*param_type),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            Expr::GameVar(name, _var_line) => {
                let lookup_name = if let Some(stripped) = name.strip_prefix('.') {
                    stripped
                } else {
                    name.as_str()
                };
                if let Some(sym) = self.registry.lookup_game_var(lookup_name)
                    && let SymbolKind::GameVar { var_type, .. } = &sym.kind
                {
                    return Some(*var_type);
                }
                None
            }
            _ => None,
        }
    }

    /// Infer the `Type` of an expression for use as a comparison type hint.
    fn infer_type(&self, expr: &Expr, locals: &SymbolTable) -> Option<Type> {
        match expr {
            Expr::LocalVar(name, _) | Expr::ArrayAccess { name, .. } => {
                if let Some(sym) = locals.lookup(name) {
                    match &sym.kind {
                        SymbolKind::LocalVar { var_type, .. } => Some(*var_type),
                        SymbolKind::ScriptParam { param_type, .. } => Some(*param_type),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            Expr::GameVar(name, _var_line) => {
                let lookup_name = if let Some(stripped) = name.strip_prefix('.') {
                    stripped
                } else {
                    name.as_str()
                };
                if let Some(sym) = self.registry.lookup_game_var(lookup_name)
                    && let SymbolKind::GameVar { var_type, .. } = &sym.kind
                {
                    return Some(*var_type);
                }
                None
            }
            Expr::CommandCall { name, args, .. } => {
                command_returns(self.registry, name, args).first().copied()
            }
            Expr::Identifier(name) => {
                // Zero-arg commands used without parens (e.g. `loc_category`)
                let lookup = name.trim_start_matches('.');
                if let Some(sym) = self.registry.lookup_command(lookup)
                    && let SymbolKind::Command { return_types, .. } = &sym.kind
                {
                    return return_types.first().copied();
                }
                None
            }
            _ => None,
        }
    }

    fn type_to_type_char(&self, t: Type) -> char {
        match t.base_type() {
            BaseVarType::String => 's',
            BaseVarType::Long => 'l',
            BaseVarType::Integer => {
                // Use the type_chars map for more precise type chars
                // (e.g., namedobj='O', playeruid='p')
                for (name, &tc) in &self.registry.type_chars {
                    if let Some(from_type) = Type::from_name(name)
                        && from_type == t
                    {
                        return (tc as u8) as char;
                    }
                }
                'i'
            }
        }
    }

    fn known_command_type_char(name: &str) -> char {
        // Commands whose return type is not in the sym file but is known
        match name {
            "uid" => 'p',     // PlayerUid
            "npc_uid" => 'u', // NpcUid
            "displayname" | "name" | "npc_name" | "oc_name" | "oc_cert" => 's',
            _ => 'i',
        }
    }

    /// Returns `Some(error message)` if `[trigger,entity_name]` resolved a
    /// trigger byte but failed to resolve `entity_name` to a real subject,
    /// which would silently produce an unreachable script (lookup_key = -1).
    /// Returns `None` for legitimate cases:
    ///   - bare `_` wildcard (global trigger, no subject)
    ///   - `_category` form (category lookup — caller validates separately)
    ///   - coord-shaped triggers (`zone`, `zoneexit`, `mapzone`, `mapzoneexit`)
    ///   - name-keyed triggers (`queue`, `timer`, `walktrigger`, `proc`, `label`, …)
    pub fn validate_trigger_subject(
        trigger: &str,
        entity_name: &str,
        registry: &SymbolRegistry,
    ) -> Option<String> {
        if entity_name.is_empty() || entity_name == "_" {
            return None;
        }
        // Category subjects are validated by their own path; skip.
        if entity_name.starts_with('_') {
            return None;
        }
        // Triggers whose subject is a coord, has no subject at all, or is
        // historically not validated (ai_queue/ai_timer) — see trigger_table.
        if !registry
            .trigger(trigger)
            .is_some_and(|trigger| trigger.validates_subject)
        {
            return None;
        }
        let key = Self::compute_lookup_key(trigger, entity_name, registry);
        if key == -1 {
            let hint = if entity_name.contains(':') {
                let (iface, comp) = entity_name.split_once(':').unwrap();
                format!(
                    "interface:component subject — check interface.pack for either an if3 entry \
                     `<iface_id>:<comp_id>=<comp_name>` (with iface_id matching `{iface}`) \
                     or an if1 entry `<flat_id>={iface}:{comp}`"
                )
            } else {
                "Likely a typo or missing pack entry (check interface.pack / npc.pack / obj.pack / loc.pack)".to_string()
            };
            return Some(format!(
                "[{trigger},{entity_name}] — subject `{entity_name}` did not resolve to an entity. \
                 {hint}. Script will compile but never dispatch."
            ));
        }
        None
    }

    /// Compute the CS2 Neptune lookup key for a script.
    /// Formula: `entity_id * 1024 + 512 + trigger_byte`, or -1 if not applicable.
    /// For global scripts (entity="_"), returns just `trigger_byte`.
    pub fn compute_lookup_key(trigger: &str, entity_name: &str, registry: &SymbolRegistry) -> i32 {
        if let Some(resolver) = registry
            .profile
            .as_ref()
            .and_then(|profile| profile.lookup_key)
        {
            return resolver(trigger, entity_name, registry);
        }
        // Trigger byte from the central trigger_table. Unknown triggers
        // (queue, softtimer, timer, walktrigger, proc, label, command,
        // clientscript, debugproc) are name-keyed and have no byte.
        let trigger_byte = match registry.trigger(trigger).and_then(|trigger| trigger.byte) {
            Some(b) => b as i64,
            None => return -1,
        };

        // Global scripts with no specific entity return just the trigger byte
        if entity_name == "_" {
            return trigger_byte as i32;
        }

        // Coordinate-based triggers: parse "level_bx_by" format
        if matches!(trigger, "mapzone" | "mapzoneexit") {
            let parts: Vec<&str> = entity_name.splitn(4, '_').collect();
            if parts.len() >= 3
                && let (Ok(bx), Ok(by)) = (parts[1].parse::<i64>(), parts[2].parse::<i64>())
            {
                let entity_id: i64 = ((bx & 3) << 20) | (by << 6);
                return (entity_id * 1024 + 512 + trigger_byte) as i32;
            }
            return -1;
        }

        // Coordinate-based triggers: parse "level_bx_by_lx_lz" format
        if matches!(trigger, "zone" | "zoneexit") {
            let parts: Vec<&str> = entity_name.splitn(6, '_').collect();
            if parts.len() >= 5
                && let (Ok(bx), Ok(by), Ok(lx), Ok(lz)) = (
                    parts[1].parse::<i64>(),
                    parts[2].parse::<i64>(),
                    parts[3].parse::<i64>(),
                    parts[4].parse::<i64>(),
                )
            {
                let entity_id: i64 = ((bx & 3) << 20) | (by << 6) | (lx << 14) | lz;
                return (entity_id * 1024 + 512 + trigger_byte) as i32;
            }
            return -1;
        }

        // Category-based entities: entity names starting with '_' reference a category
        // (e.g. [opheldu,_alcoholic_drinks] → category "alcoholic_drinks").
        // These use offset 256 instead of 512 in the lookupKey formula.
        //
        // NOTE: the bare `_` (pure wildcard) case is handled earlier in
        // this function (entity_name == "_" → returns just trigger_byte).
        if let Some(cat_name) = entity_name.strip_prefix('_') {
            if let Some(sym) = registry.lookup_entity_id_typed(cat_name, Type::Category) {
                return (sym as i64 * 1024 + 256 + trigger_byte) as i32;
            }
            return -1;
        }

        // Component subject in `interface:component` form (e.g. `options:com_14`).
        // The subject is the packed `(iface_id << 16) | comp_id` registered by
        // symloader's `registry.components` map. Used by if_button / inv_button
        // triggers — their dispatch hashes iface+comp into 32 bits.
        if let Some((iface_name, comp_name)) = entity_name.split_once(':') {
            if let Some(packed) = registry.lookup_component(iface_name, comp_name) {
                return (packed as i64 * 1024 + 512 + trigger_byte) as i32;
            }
            return -1;
        }

        // Type-aware entity lookup so that e.g. "potato" resolves to loc_id
        // for [oploc2,potato] rather than the obj_id that has higher flat
        // priority. Trigger → entity-type routing lives in trigger_table.
        if let Some(entity_type) = registry
            .trigger(trigger)
            .and_then(|trigger| trigger.subject_type)
            && let Some(entity_id) = registry.lookup_entity_id_typed(entity_name, entity_type)
        {
            return (entity_id as i64 * 1024 + 512 + trigger_byte) as i32;
        }

        // Fallback: flat entity_ids lookup
        if let Some(e) = registry.lookup_entity_id(entity_name) {
            return (e.id as i64 * 1024 + 512 + trigger_byte) as i32;
        }
        -1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Type;

    fn compile_fixture(source: &str, registry: &SymbolRegistry) -> CompiledScript {
        let path = std::path::PathBuf::from("fixture.rs2");
        let tokens = crate::lexer::Lexer::new(source, &path).tokenize().unwrap();
        let file = Parser::new(tokens, &path).parse().unwrap();
        let [script] = file.scripts.as_slice() else {
            panic!("expected one script");
        };
        let mut compiler = Compiler::new(registry);
        compiler.implicit_return = false;
        let compiled = compiler.compile_script(script);
        assert!(compiler.errors.is_empty(), "{:?}", compiler.errors);
        compiled
    }

    #[test]
    fn compiles_377_starred_queues_with_distinct_opcodes_and_target_bits() {
        use crate::opcodes::opcode_377;

        for (name, wire, fixed, delay_args) in [
            ("queue", 2099, 2098, "7"),
            ("weakqueue", 2137, 2136, "7"),
            ("strongqueue", 2125, 2124, "7"),
            ("longqueue", 2064, 2063, "7, 2"),
        ] {
            let mut registry = SymbolRegistry::new();
            let queue = registry.register_script("work".into(), "queue".into(), vec![], vec![]);
            assert_eq!(opcode_377(name), Some(fixed));
            let starred = format!("{name}*");
            let secondary = format!(".{starred}");
            let mut params = vec![Type::Queue, Type::Int];
            if name == "longqueue" {
                params.push(Type::Int);
            }
            registry.register_command(
                starred.clone(),
                opcode_377(&starred).unwrap().into(),
                params,
                vec![],
            );
            for (cmd, operand) in [(&starred, 0), (&secondary, 1)] {
                assert_eq!(opcode_377(cmd), Some(wire));
                let source = format!(
                    "[proc,enqueue]\n{cmd}(work, {delay_args})(42, \"step\", 0_29_72_56_24);\nreturn;"
                );
                let script = compile_fixture(&source, &registry);
                let code: Vec<_> = script
                    .instructions
                    .iter()
                    .filter(|inst| inst.opcode != Opcode::LineNumber)
                    .collect();
                assert!(matches!(code[0].operand, Operand::Int(id) if id == queue));
                let [descriptor, call, ret] = code[code.len() - 3..] else {
                    panic!("missing queue call");
                };
                assert!(matches!(descriptor.operand, Operand::Str(i)
                    if descriptor.opcode == Opcode::PushConstantString && &*script.strings[i as usize] == "isc"));
                assert!(matches!(call.operand, Operand::Int(id)
                    if call.opcode == Opcode::Command && id == (i32::from(wire) | (operand << 16))));
                assert_eq!(ret.opcode, Opcode::Return);
            }
        }
    }

    #[test]
    fn interpolation_emits_unknown_names_as_strings_and_resolves_known_commands() {
        let mut registry = SymbolRegistry::new();
        registry.register_command("displayname".into(), 17, vec![], vec![Type::String]);
        let script = compile_fixture(
            r#"[proc,interpolation]()(string)
            return("<p,neutral>Hello, <p_name> and <hn> (<displayname>)");"#,
            &registry,
        );
        let tokens: Vec<_> = script
            .instructions
            .iter()
            .filter(|inst| inst.opcode != Opcode::LineNumber)
            .map(|inst| match (inst.opcode, &inst.operand) {
                (Opcode::PushConstantString, Operand::Str(i)) => &*script.strings[*i as usize],
                (Opcode::Command, Operand::Int(17)) => "displayname command",
                (Opcode::JoinString, Operand::StringCount(8)) => "join 8",
                (Opcode::Return, _) => "return",
                _ => panic!("unexpected interpolation instruction: {inst:?}"),
            })
            .collect();
        assert_eq!(
            tokens,
            [
                "<p,neutral>",
                "Hello, ",
                "p_name",
                " and ",
                "hn",
                " (",
                "displayname command",
                ")",
                "join 8",
                "return",
            ]
        );

        let single = compile_fixture(
            r#"[proc,interpolation]()(string)
            return("<hn>");"#,
            &registry,
        );
        let code: Vec<_> = single
            .instructions
            .iter()
            .filter(|inst| inst.opcode != Opcode::LineNumber)
            .collect();
        assert!(matches!(
            code.as_slice(),
            [
                Instruction { opcode: Opcode::PushConstantString, operand: Operand::Str(i) },
                Instruction { opcode: Opcode::Return, .. }
            ] if &*single.strings[*i as usize] == "hn"
        ));
    }

    #[test]
    fn modulo_gamevars_and_plus_suffixes_compile_without_ambiguity() {
        let mut registry = SymbolRegistry::new();
        registry.register_game_var("2_counter".into(), Type::Int, 31, "varpbit".into());
        registry.register_command("value+".into(), 1001, vec![], vec![Type::Int]);
        registry.register_command("value++".into(), 1002, vec![], vec![Type::Int]);
        let script = compile_fixture(
            "[proc,operators]()(int)\nreturn(calc(%2_counter%3+(value+) + value++));",
            &registry,
        );
        let ops: Vec<_> = script
            .instructions
            .iter()
            .filter(|inst| inst.opcode != Opcode::LineNumber)
            .map(|inst| match inst.operand {
                Operand::Int(value) => (inst.opcode, value),
                Operand::None => (inst.opcode, 0),
                _ => panic!("unexpected operator instruction: {inst:?}"),
            })
            .collect();
        assert_eq!(
            ops,
            [
                (Opcode::PushVarpBit, 31),
                (Opcode::PushConstantInt, 3),
                (Opcode::Modulo, 0),
                (Opcode::Command, 1001),
                (Opcode::Add, 0),
                (Opcode::Command, 1002),
                (Opcode::Add, 0),
                (Opcode::Return, 0),
            ]
        );
        assert_eq!(Type::from_name("varbit"), Some(Type::VarpBit));
    }

    #[test]
    fn switch_patterns_share_the_body_and_do_not_consume_a_bare_command() {
        let mut registry = seed_registry();
        registry.register_entity_id("bronze_sword".into(), Type::Obj, 1300);
        registry.register_command("action".into(), 1001, vec![], vec![]);
        let script = compile_fixture(
            "[proc,items](obj $item)\nswitch_obj($item) {\n\
             case bronze_axe, bronze_sword:action;\ncase default: return;\n}",
            &registry,
        );
        let table = &script.switch_tables[0];
        let [(1351, axe), (1300, sword)] = table.as_ref() else {
            panic!("wrong switch entries: {table:?}");
        };
        assert_eq!(axe, sword);
        let first = script.instructions[*axe..]
            .iter()
            .find(|inst| inst.opcode != Opcode::LineNumber)
            .unwrap();
        assert!(matches!(first.operand, Operand::Int(1001)) && first.opcode == Opcode::Command);
    }

    /// Build a registry seeded with a few entities and one interface+component
    /// pair, mimicking the shape symloader produces from interface.pack /
    /// npc.pack / obj.pack.
    fn seed_registry() -> SymbolRegistry {
        let mut r = SymbolRegistry::new();
        // Interface 261 = "options", with component 14 = "com_14".
        // Key uses normalized form (com14) matching what symloader produces.
        r.register_entity_id("options".into(), Type::Interface, 261);
        r.register_entity_id("com14".into(), Type::Component, 14);
        r.components
            .insert("options:com14".into(), (261 << 16) | 14);
        // An npc + obj entity for non-interface trigger tests.
        r.register_entity_id("man".into(), Type::Npc, 1);
        r.register_entity_id("bronze_axe".into(), Type::Obj, 1351);
        r
    }

    #[test]
    fn if_button_resolves_interface_component_form() {
        let r = seed_registry();
        let key = Compiler::compute_lookup_key("if_button", "options:com_14", &r);
        let expected = ((261i64 << 16 | 14) * 1024 + 512 + 147) as i32;
        assert_eq!(key, expected);
        // And the lookup-key wraps to match the engine's
        // ServerTriggerType::IfButton::lookup_key_subject(com_hash) where
        // com_hash = iface*65536 + comp.
        let com_hash = (261i64 << 16 | 14) as i32;
        let engine_key = (com_hash as i64 * 1024 + 512 + 147) as i32;
        assert_eq!(key, engine_key);
    }

    #[test]
    fn validate_warns_on_unresolved_if_button_subject() {
        let r = seed_registry();
        // Unknown component name — old bug shape (would silently never dispatch).
        let warning =
            Compiler::validate_trigger_subject("if_button", "options:com_does_not_exist", &r);
        assert!(
            warning.is_some(),
            "expected a warning for unresolved subject"
        );
        assert!(warning.unwrap().contains("did not resolve"));
    }

    #[test]
    fn validate_silent_on_resolvable_subject() {
        let r = seed_registry();
        assert!(Compiler::validate_trigger_subject("if_button", "options:com_14", &r).is_none());
        assert!(Compiler::validate_trigger_subject("opnpc1", "man", &r).is_none());
        assert!(Compiler::validate_trigger_subject("opheld1", "bronze_axe", &r).is_none());
    }

    #[test]
    fn validate_silent_on_wildcards_and_categories() {
        let r = seed_registry();
        // Bare `_` — global trigger, no subject.
        assert!(Compiler::validate_trigger_subject("opheld1", "_", &r).is_none());
        // `_category` form — caller validates separately.
        assert!(Compiler::validate_trigger_subject("opheldu", "_alcoholic_drinks", &r).is_none());
    }

    #[test]
    fn validate_silent_on_name_keyed_triggers() {
        let r = seed_registry();
        // queue/timer/walktrigger/proc are name-keyed; `lookup_key = -1` is correct.
        assert!(Compiler::validate_trigger_subject("queue", "my_queue", &r).is_none());
        assert!(Compiler::validate_trigger_subject("timer", "my_timer", &r).is_none());
        assert!(Compiler::validate_trigger_subject("proc", "my_proc", &r).is_none());
    }

    #[test]
    fn validate_silent_on_coord_triggers() {
        let r = seed_registry();
        // Coord-shaped names are parsed from the entity string itself.
        assert!(Compiler::validate_trigger_subject("zone", "0_50_50_10_10", &r).is_none());
    }

    #[test]
    fn validate_warns_on_unknown_npc_subject() {
        let r = seed_registry();
        let warning = Compiler::validate_trigger_subject("opnpc1", "not_a_real_npc", &r);
        assert!(warning.is_some());
    }

    /// An npc AI trigger binds its subject as the npc even when an obj of the
    /// same name was registered after it (obj.pack loads after npc.pack, so
    /// the obj owns the untyped name). Rev 647 names npc 708 and a dummy obj
    /// 9952 both `imp`: `[ai_timer,imp]` keyed to the obj and never ran.
    #[test]
    fn npc_ai_triggers_bind_the_npc_over_a_same_named_obj() {
        let mut r = SymbolRegistry::new();
        r.register_entity_id("imp".into(), Type::Npc, 708);
        r.register_entity_id("imp".into(), Type::Obj, 9952);
        for (trigger, byte) in [
            ("ai_timer", 139),
            ("ai_queue2", 118),
            ("ai_applayer2", 102),
            ("ai_opplayer2", 109),
            ("ai_oploc1", 80),
            ("ai_apobj1", 45),
            ("ai_spawn", 166),
            ("ai_despawn", 167),
        ] {
            assert_eq!(
                Compiler::compute_lookup_key(trigger, "imp", &r),
                708 * 1024 + 512 + byte,
                "[{trigger},imp]"
            );
        }
        // An npc category still keys by the category.
        r.register_entity_id("demons".into(), Type::Category, 7);
        assert_eq!(
            Compiler::compute_lookup_key("ai_timer", "_demons", &r),
            7 * 1024 + 256 + 139
        );
        // A held-item trigger still binds the obj.
        assert_eq!(
            Compiler::compute_lookup_key("opheld1", "imp", &r),
            9952 * 1024 + 512 + 140
        );
    }

    #[test]
    fn a_type_argument_names_the_type_before_any_command() {
        let mut r = seed_registry();
        r.register_command("stat".into(), 3, vec![Type::Stat], vec![Type::Int]);
        r.register_command(
            "enum_hasoutput".into(),
            4,
            vec![Type::Int, Type::Enum, Type::Int],
            vec![Type::Boolean],
        );
        r.type_chars.insert("stat".into(), 'S' as i32);
        r.type_arguments.insert("enum_hasoutput".into(), 1);
        let mut c = Compiler::new(&r);
        let mut out = CompiledScript::new("t".into(), 0);
        let mut locals = SymbolTable::new();
        c.compile_expr_hinted(
            &Expr::CommandCall {
                name: "enum_hasoutput".into(),
                args: vec![
                    Expr::Identifier("stat".into()),
                    Expr::IntLiteral(5472),
                    Expr::IntLiteral(0),
                ],
                arg_lines: vec![],
                call_line: 0,
            },
            &mut out,
            &mut locals,
            None,
        );
        assert!(
            matches!(out.instructions[0].operand, Operand::Int(83)),
            "{:?}",
            out.instructions
        );
        assert!(
            !out.instructions
                .iter()
                .any(|i| i.opcode == Opcode::Command && matches!(i.operand, Operand::Int(3))),
            "{:?}",
            out.instructions
        );
    }

    #[test]
    fn bare_command_sharing_a_trigger_name_compiles_to_the_command() {
        // `if_close` is BOTH the close command (opcode 2033) and the
        // `[if_close,...]` trigger (byte 148). A bare `if_close` statement must
        // compile to the COMMAND. Regression: the trigger byte used to shadow
        // the command in general identifier resolution, so `if_close` silently
        // compiled to `push_int(148)` and the close was dropped at runtime.
        let mut r = seed_registry();
        r.register_command("if_close".into(), 2033, vec![], vec![]);
        let mut c = Compiler::new(&r);
        let mut out = CompiledScript::new("t".into(), 0);
        let mut locals = SymbolTable::new();
        c.compile_expr_hinted(
            &Expr::Identifier("if_close".into()),
            &mut out,
            &mut locals,
            None,
        );
        assert!(
            out.instructions
                .iter()
                .any(|i| i.opcode == Opcode::Command && matches!(i.operand, Operand::Int(2033))),
            "bare `if_close` should emit Command(2033), got {:?}",
            out.instructions
        );
        assert!(
            !out.instructions
                .iter()
                .any(|i| matches!(i.operand, Operand::Int(148))),
            "bare `if_close` must NOT emit the trigger byte 148: {:?}",
            out.instructions
        );
    }

    #[test]
    fn test_commands_resolve_names_to_ids_but_only_for_themselves() {
        // The name->int resolution is scoped to test_op/wait_for arguments only;
        // it must never leak into general identifier resolution.
        let mut r = seed_registry();
        r.register_command("mes".into(), 2064, vec![Type::String], vec![]);
        r.register_command("if_close".into(), 2033, vec![], vec![]);
        let c = Compiler::new(&r);

        // test_op(oploc1, ...): trigger name -> trigger byte (oploc1 = 66).
        let mut out = CompiledScript::new("t".into(), 0);
        assert!(c.try_emit_test_command_id_arg(
            "test_op",
            &Expr::Identifier("oploc1".into()),
            Some(Type::Int),
            &mut out
        ));
        let last = out.instructions.last().expect("an instruction");
        assert!(
            matches!(last.operand, Operand::Int(66)),
            "got {:?}",
            last.operand
        );

        // wait_for(mes, ...): command name -> command opcode (mes = 2064).
        let mut out = CompiledScript::new("t".into(), 0);
        assert!(c.try_emit_test_command_id_arg(
            "wait_for",
            &Expr::Identifier("mes".into()),
            Some(Type::Int),
            &mut out
        ));
        let last = out.instructions.last().expect("an instruction");
        assert!(
            matches!(last.operand, Operand::Int(2064)),
            "got {:?}",
            last.operand
        );

        // A NON-test command does not trigger the resolution, so `if_close`
        // is left for normal resolution (→ its command opcode) downstream.
        let mut out = CompiledScript::new("t".into(), 0);
        assert!(!c.try_emit_test_command_id_arg(
            "mes",
            &Expr::Identifier("if_close".into()),
            Some(Type::Int),
            &mut out
        ));
        assert!(out.instructions.is_empty());

        // A non-int parameter position is never treated as an id.
        let mut out = CompiledScript::new("t".into(), 0);
        assert!(!c.try_emit_test_command_id_arg(
            "test_op",
            &Expr::Identifier("oploc1".into()),
            Some(Type::Loc),
            &mut out
        ));
    }
}
