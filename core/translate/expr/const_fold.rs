//! Bind-time integer constant folding (T14 slice 1).
//!
//! Folds arithmetic over integer literals only (`+`, `-`, `*`, `&`, `|`,
//! `<<`, `>>`, unary `-`/`~`) using checked i64 operations. The pass is
//! total and declining: overflow, division/modulo, shifts out of range,
//! and any non-integer operand leave the expression for the VDBE, so
//! SQLite's reached-only error semantics and PostgreSQL's plan-time
//! semantics are both preserved. Function-call subtrees are skipped
//! entirely: the binder has already cloned call arguments into
//! aggregate/window entries, and rewriting only the tree copies would
//! desynchronize them. Subquery bodies are bound separately and are
//! not descended into here.
//!
//! Results are encoded in parser shape: non-negative as a numeric
//! literal, negative as unary minus over the magnitude (i64::MIN is
//! declined), matching what existing consumers expect.

use crate::ast::{Expr, Literal, Operator, UnaryOperator};
use crate::numeric::Numeric;
use crate::types::Value;
use crate::util::parse_numeric_literal;

use super::walk::{walk_expr_mut, WalkControl};

pub(crate) fn fold_int_constant_exprs(expr: &mut Expr) {
    // Pre-order walk with fixpoint repetition: a node folds only once
    // its operands are literals, and children fold in the same pass
    // after their parent was visited, so repeat until stable. Each
    // fold strictly reduces the arithmetic node count, guaranteeing
    // termination.
    loop {
        let mut changed = false;
        let _ = walk_expr_mut(expr, &mut |e| match e {
            Expr::FunctionCall { .. }
            | Expr::FunctionCallStar { .. }
            | Expr::Subquery(_)
            | Expr::Exists(_) => Ok(WalkControl::SkipChildren),
            Expr::Binary(lhs, op, rhs) => {
                if let Some(value) = try_fold_binary(*op, lhs, rhs) {
                    if let Some(encoded) = encode_int(value) {
                        if encoded != *e {
                            *e = encoded;
                            changed = true;
                        }
                    }
                }
                Ok(WalkControl::Continue)
            }
            Expr::Unary(op, inner) => {
                if let Some(value) = try_fold_unary(*op, inner) {
                    if let Some(encoded) = encode_int(value) {
                        // Canonical negative literals encode to the same
                        // unary-minus shape; folding them is the identity
                        // and must not loop.
                        if encoded != *e {
                            *e = encoded;
                            changed = true;
                        }
                    }
                }
                Ok(WalkControl::Continue)
            }
            _ => Ok(WalkControl::Continue),
        });
        if !changed {
            break;
        }
    }
}

fn try_fold_binary(op: Operator, lhs: &Expr, rhs: &Expr) -> Option<i64> {
    let a = int_literal_value(lhs)?;
    let b = int_literal_value(rhs)?;
    match op {
        Operator::Add => a.checked_add(b),
        Operator::Subtract => a.checked_sub(b),
        Operator::Multiply => a.checked_mul(b),
        Operator::BitwiseAnd => Some(a & b),
        Operator::BitwiseOr => Some(a | b),
        Operator::LeftShift => {
            if (0..64).contains(&b) {
                a.checked_shl(b as u32)
            } else {
                None
            }
        }
        Operator::RightShift => {
            if (0..64).contains(&b) {
                a.checked_shr(b as u32)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn try_fold_unary(op: UnaryOperator, inner: &Expr) -> Option<i64> {
    let v = int_literal_value(inner)?;
    match op {
        UnaryOperator::Negative => v.checked_neg(),
        UnaryOperator::BitwiseNot => Some(!v),
        _ => None,
    }
}

fn int_literal_value(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(Literal::Numeric(text)) => match parse_numeric_literal(text).ok()? {
            Value::Numeric(Numeric::Integer(i)) => Some(i),
            _ => None,
        },
        Expr::Unary(UnaryOperator::Negative, inner) => int_literal_value(inner)?.checked_neg(),
        Expr::Parenthesized(exprs) if exprs.len() == 1 => int_literal_value(&exprs[0]),
        _ => None,
    }
}

fn encode_int(value: i64) -> Option<Expr> {
    if value >= 0 {
        Some(Expr::Literal(Literal::Numeric(value.to_string())))
    } else {
        let magnitude = value.checked_abs()?;
        Some(Expr::Unary(
            UnaryOperator::Negative,
            Box::new(Expr::Literal(Literal::Numeric(magnitude.to_string()))),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Name;

    fn num(n: i64) -> Expr {
        encode_int(n).unwrap()
    }

    fn binary(lhs: Expr, op: Operator, rhs: Expr) -> Expr {
        Expr::Binary(Box::new(lhs), op, Box::new(rhs))
    }

    #[test]
    fn folds_nested_arithmetic_to_fixpoint() {
        let mut expr = binary(
            num(1),
            Operator::Add,
            binary(num(2), Operator::Multiply, num(3)),
        );
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(7));
        let mut expr = binary(
            binary(num(1), Operator::Add, num(2)),
            Operator::Multiply,
            binary(num(3), Operator::Subtract, num(10)),
        );
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(-21));
    }

    #[test]
    fn declines_overflow_and_division() {
        let mut expr = binary(num(i64::MAX), Operator::Add, num(1));
        fold_int_constant_exprs(&mut expr);
        assert!(matches!(expr, Expr::Binary(..)), "overflow must decline");
        let mut expr = binary(num(6), Operator::Divide, num(2));
        fold_int_constant_exprs(&mut expr);
        assert!(
            matches!(expr, Expr::Binary(..)),
            "division is not folded in slice 1"
        );
    }

    #[test]
    fn shifts_and_unary() {
        let mut expr = binary(num(1), Operator::LeftShift, num(3));
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(8));
        let mut expr = binary(num(256), Operator::RightShift, num(2));
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(64));
        let mut expr = binary(num(8), Operator::LeftShift, num(-1));
        fold_int_constant_exprs(&mut expr);
        assert!(matches!(expr, Expr::Binary(..)), "negative shift declines");
        let mut expr = Expr::Unary(UnaryOperator::BitwiseNot, Box::new(num(0)));
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(-1));
        let mut expr = Expr::Unary(
            UnaryOperator::Negative,
            Box::new(Expr::Unary(UnaryOperator::Negative, Box::new(num(5)))),
        );
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(5));
    }

    #[test]
    fn function_subtrees_are_untouched() {
        let mut expr = Expr::FunctionCall {
            name: Name::exact("abs".to_owned()),
            distinctness: None,
            args: vec![Box::new(binary(num(1), Operator::Subtract, num(5)))],
            order_by: vec![],
            within_group: vec![],
            filter_over: crate::ast::FunctionTail {
                filter_clause: None,
                over_clause: None,
            },
            schema_expr: Default::default(),
        };
        fold_int_constant_exprs(&mut expr);
        if let Expr::FunctionCall { args, .. } = &expr {
            assert!(matches!(args[0].as_ref(), Expr::Binary(..)));
        } else {
            panic!("expected function call");
        }
    }

    #[test]
    fn decline_edge_cases() {
        // Shift counts outside 0..64 decline to the VDBE.
        let mut expr = binary(num(1), Operator::LeftShift, num(64));
        fold_int_constant_exprs(&mut expr);
        assert!(matches!(expr, Expr::Binary(..)));
        // 1 << 63 produces i64::MIN, which has no parser-shape encoding.
        let mut expr = binary(num(1), Operator::LeftShift, num(63));
        fold_int_constant_exprs(&mut expr);
        assert!(matches!(expr, Expr::Binary(..)));
        // Underscore separators parse through the literal parser.
        let mut expr = Expr::Binary(
            Box::new(Expr::Literal(Literal::Numeric("1_000".to_owned()))),
            Operator::Add,
            Box::new(num(1)),
        );
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(1001));
        // Parenthesized operands unwrap syntactically.
        let mut expr = binary(
            Expr::Parenthesized(vec![Box::new(num(2))]),
            Operator::Multiply,
            num(3),
        );
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(6));
        // Unary plus is left alone (and terminates).
        let mut expr = Expr::Unary(UnaryOperator::Positive, Box::new(num(5)));
        fold_int_constant_exprs(&mut expr);
        assert!(matches!(expr, Expr::Unary(UnaryOperator::Positive, _)));
    }

    #[test]
    fn hex_literals_fold() {
        let mut expr = Expr::Binary(
            Box::new(Expr::Literal(Literal::Numeric("0x10".to_owned()))),
            Operator::Add,
            Box::new(num(1)),
        );
        fold_int_constant_exprs(&mut expr);
        assert_eq!(int_literal_value(&expr), Some(17));
    }
}
