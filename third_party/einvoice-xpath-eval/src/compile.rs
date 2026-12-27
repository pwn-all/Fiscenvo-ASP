//! Static analysis: an expression of the syntax tree becomes an evaluable tree in which
//! functions and variables are resolved, numeric literals are values, and every path step
//! knows how its result is to be ordered.
//!
//! The analysis also computes, for each subexpression, what is statically known of its
//! value: whether it has at most one item, whether its items are nodes or atomic values,
//! and for node sequences whether they come out in document order without duplicates
//! (and whether no node is an ancestor of another). These properties choose the
//! evaluation strategy, never the result: a path whose order is known is evaluated
//! lazily, one whose order is not is sorted; a general comparison reads first the
//! operand known to be a single item, as Saxon does.
//!
//! It also infers the static item type of every subexpression as Saxon-HE 12.10 does
//! (`Expression.getItemType`, with the literals it folds), as far as it decides a
//! result (see [`StaticType`]): the constructor `xs:decimal` strips the trailing zeros of
//! an argument that is statically an `xs:integer` and returns unchanged one that is
//! statically an `xs:decimal` (an `xs:integer` value stays one); `div` of operands
//! statically `xs:decimal` or `xs:integer`, not both `xs:integer`, is a decimal division
//! even of two integer values ([`Calculator`]). The types of the host's variables and
//! functions come from the static context ([`ValueType`]).

use std::sync::Arc;

use einvoice_xdm::{AtomicType, AtomicValue, Decimal, Integer, XPathRegex, ops, parse_double};
use einvoice_xpath::{self as ast, AtomicKind, KindTest, NameOrWildcard, NameTest, QName};

use crate::context::{
    Cardinality, Clock, Context, DynamicContext, FunctionId, NoHost, StaticContext, VariableId,
    VariableInfo,
};
use crate::error::{Error, ErrorCode, Result, err};
use crate::functions::{self, Builtin, Returns};
use crate::item::Item;
use crate::tree::{Document, NodeAxis, NodeKind};

/// A compiled expression.
#[derive(Debug, Clone)]
pub(crate) enum Expr {
    Literal(AtomicValue),
    ContextItem,
    /// `/`: the document node of the context node's tree.
    Root,
    /// A range variable of `for`, `some`, `every`: its distance from the innermost one.
    Local(usize),
    External(VariableId),
    Sequence(Vec<Expr>),
    Filter {
        base: Box<Expr>,
        predicates: Vec<Predicate>,
    },
    Step(Box<Step>),
    Path {
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        mode: PathMode,
        /// Whether `rhs` reads the context size, so that `lhs` must be counted first.
        rhs_uses_last: bool,
    },
    /// `lhs | rhs`; each flag says whether that operand is known to deliver document
    /// order without duplicates (it is read lazily) or not (it is sorted first).
    Union {
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        lhs_ordered: bool,
        rhs_ordered: bool,
    },
    Negate(Box<Expr>),
    Arithmetic {
        op: ops::ArithmeticOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        calculator: Calculator,
    },
    Range(Box<Expr>, Box<Expr>),
    GeneralComparison {
        op: ops::ComparisonOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
        strategy: CompareStrategy,
    },
    ValueComparison {
        op: ops::ComparisonOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    If {
        condition: Box<Expr>,
        then: Box<Expr>,
        otherwise: Box<Expr>,
    },
    For {
        sequence: Box<Expr>,
        body: Box<Expr>,
    },
    Quantified {
        every: bool,
        sequence: Box<Expr>,
        satisfies: Box<Expr>,
    },
    InstanceOf {
        operand: Box<Expr>,
        item: ItemTest,
        occurrence: ast::Occurrence,
    },
    Castable {
        operand: Box<Expr>,
        target: AtomicType,
        allows_empty: bool,
    },
    /// `operand cast as target` (`?` when `allows_empty`). `upcast` as for
    /// [`CallData::Upcast`]: an `xs:decimal` target and an operand statically typed
    /// `xs:integer`.
    Cast {
        operand: Box<Expr>,
        target: AtomicType,
        allows_empty: bool,
        upcast: bool,
    },
    Call {
        function: Builtin,
        args: Vec<Expr>,
        data: CallData,
    },
    HostCall {
        id: FunctionId,
        args: Vec<HostArg>,
    },
}

/// An argument of a call to a host function: shared, so that the host can be given it to
/// evaluate later ([`crate::Argument`]), and whether Saxon evaluates it lazily.
#[derive(Debug, Clone)]
pub(crate) struct HostArg {
    pub(crate) expr: Arc<Expr>,
    /// Saxon evaluates the argument of a user function call lazily unless it depends on
    /// the current item, the position or size of the focus, or calls a user function
    /// (`UserFunctionCall.allocateArgumentEvaluators`, dependencies 877).
    pub(crate) lazy: bool,
}

/// What a call to a built-in function needs beyond its arguments.
#[derive(Debug, Clone)]
pub(crate) enum CallData {
    None,
    /// The regular expression of `matches`, `replace` or `tokenize` when pattern and
    /// flags are literals, compiled once (an invalid one is reported when called).
    Regex(Arc<std::result::Result<XPathRegex, Error>>),
    /// The property named by the literal argument of `system-property`.
    Property(QName),
    /// The answer of `element-available` or `function-available`, known when the call is
    /// compiled (its arguments are literals).
    Available(bool),
    /// The static base URI, for `document()` of strings.
    Base(Option<String>),
    /// The timezone of `adjust-date(Time)-to-timezone`, in minutes, from its literal argument;
    /// `None` takes the timezone away.
    Timezone(Option<i16>),
    /// `xs:decimal` of an argument whose static type is `xs:integer`: Saxon-HE 12.10
    /// casts it with its up-casting converter, which strips the trailing zeros
    /// (`AtomicValue::upcast`), where the cast of an operand typed at run time keeps
    /// scale 0.
    Upcast,
    /// `xs:decimal` of an argument whose static type is `xs:decimal`: Saxon-HE 12.10
    /// removes the cast (`CastExpression.typeCheck`, the operand and the target are the
    /// same type), so the value is returned unchanged, an `xs:integer` included.
    Unchanged,
}

/// How an arithmetic operation computes, chosen from the static types of its operands
/// as Saxon-HE 12.10 chooses its `Calculator`. Only the choices that can give another
/// result than the routine chosen from the operands' values are kept apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Calculator {
    /// From the types of the operands' values ([`ops::arithmetic`]), as Saxon's
    /// `AnyDivAny` and the calculators that compute the same.
    Dynamic,
    /// `div` of operands statically `xs:decimal` or `xs:integer`, not both
    /// `xs:integer` (`DecimalDivDecimal`): a decimal division even of two integer
    /// values, each taken at scale 0, so never an `xs:integer` and never the scale of
    /// an integer division (which strips a 64-bit operand Saxon does not hold as an
    /// `int`, a negative one for instance).
    DecimalDivide,
}

/// An axis step.
#[derive(Debug, Clone)]
pub(crate) struct Step {
    pub(crate) axis: NodeAxis,
    pub(crate) test: NodeTest,
    pub(crate) predicates: Vec<Predicate>,
}

/// A predicate, with how its value is to be read.
#[derive(Debug, Clone)]
pub(crate) struct Predicate {
    pub(crate) expr: Expr,
    pub(crate) kind: PredicateKind,
    /// Whether the predicate reads the context size (`last()`), so that the sequence it
    /// filters must be counted first.
    pub(crate) uses_last: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PredicateKind {
    /// An integer literal: keeps the item at that position (`None`: at no position).
    Position(Option<usize>),
    /// A value that is never numeric: its effective boolean value decides.
    Boolean,
    /// Numeric (a position) or not (an effective boolean value), known at run time.
    Dynamic,
}

/// How the result of `lhs/rhs` is assembled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathMode {
    /// Nodes, already in document order without duplicates: concatenated lazily.
    Ordered,
    /// Nodes in an unknown order: sorted, duplicates removed.
    Sort,
    /// Atomic values: concatenated lazily.
    Atomic,
    /// Unknown until run time: nodes are sorted, atomic values kept, a mix is an error.
    Dynamic,
}

/// Which operand of a general comparison is read first (Saxon's comparison
/// cardinalities).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompareStrategy {
    /// Both at most one item: the left one first; an empty one gives false.
    OneToOne,
    /// The right one is at most one item: it is evaluated first, then the left one read.
    ManyToOne,
    /// The left one is at most one item: it is evaluated first, then the right one read.
    OneToMany,
    /// Items read from each side in turn, each compared with those read from the other.
    ManyToMany,
}

/// A node test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeTest {
    AnyNode,
    Kind(NodeKind),
    Named { kind: NodeKind, name: NameMatch },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NameMatch {
    Any,
    Exact {
        namespace: Option<String>,
        local: String,
    },
    Namespace(String),
    Local(String),
}

impl NodeTest {
    pub(crate) fn matches(&self, doc: &Document, index: u32) -> bool {
        let kind = doc.kind(index);
        match self {
            Self::AnyNode => true,
            Self::Kind(k) => kind == *k,
            Self::Named { kind: k, name } => {
                if kind != *k {
                    return false;
                }
                let Some(node_name) = doc.name(index) else {
                    return false;
                };
                match name {
                    NameMatch::Any => true,
                    NameMatch::Exact { namespace, local } => {
                        node_name.local == *local && node_name.namespace == *namespace
                    }
                    NameMatch::Namespace(namespace) => {
                        node_name.namespace.as_deref() == Some(namespace.as_str())
                    }
                    NameMatch::Local(local) => node_name.local == *local,
                }
            }
        }
    }
}

/// The item type of `instance of`.
#[derive(Debug, Clone)]
pub(crate) enum ItemTest {
    Atomic(AtomicType),
    Node(NodeTest),
    Any,
}

/// What is known of the items of a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kinds {
    Nodes,
    Atomics,
    Unknown,
}

/// What is known of a value, for the predicates it may appear in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Never a single numeric value: its effective boolean value decides.
    NotNumeric,
    /// May be numeric.
    Unknown,
}

/// The static item type of a value as Saxon-HE 12.10 infers it (`getItemType`), reduced
/// to the distinctions that can change a result. It decides two things: how
/// `xs:decimal` casts its argument, with the up-casting converter (trailing zeros
/// stripped) for an `xs:integer`, not at all for an `xs:decimal` (Saxon removes the cast),
/// with the converter chosen at run time otherwise (scale 0 kept for an integer); and the
/// calculator of arithmetic ([`Calculator`]). The rules are Saxon's:
///
/// * literals have their type, and so have the expressions Saxon-HE folds into literals
///   (its optimizer option `CONSTANT_FOLDING` is off, so only a few): unary minus of a
///   literal and sequences of literals when parsed, arithmetic on two literals and casts
///   of a literal when type-checked, and, when optimized, filters of a literal sequence
///   that depend on the focus only (after which what contains them is type-checked
///   again, see [`Typing`]); function calls and `if` are not folded;
/// * `count`, `string-length`, `position`, `last`, `string-to-codepoints`, `to`,
///   `xs:integer` give integers; `number` doubles; `xs:decimal` decimals, unless the cast
///   is removed (it then has the type of its argument); `distinct-values` anything; host
///   functions and variables the type the host gives ([`ValueType`]);
/// * arithmetic follows Saxon's calculators: untyped operands count as doubles, any
///   double operand gives a double, any decimal one a decimal, two integers an integer,
///   except that `div` of two integers is a decimal and `idiv` always an integer; an
///   operand of unknown type makes the result unknown;
/// * `sum` gives the common type of its atomized argument (doubles for untyped values)
///   and `xs:integer`, or the argument's type when it is exactly one item; `round`
///   and `abs` the type of their argument; `reverse`, filters, unary minus, `for` and
///   the range variables keep the type of their operand; `if` and sequences the
///   common super type of their branches or items (`()` aside), integer and decimal
///   giving decimal and any other mix giving anything;
/// * a filter `E[. instance of T]` has type `T`, unless the items of `E` are known to be
///   of type `T` (the test is then folded into `true()`);
/// * elements, attributes, text and document nodes atomize to untyped values (Saxon-HE
///   has no schema), comments and processing instructions to strings.
///
/// The context item at the top of an expression is of unknown type (the host knows
/// it); inside a predicate or on the right of `/` it has the type of the items it
/// ranges over. Saxon computes these types at several moments of the compilation of a
/// stylesheet, which [`Typing`] keeps apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StaticType {
    /// No item: the empty sequence (Saxon's `ErrorType`), neutral in a common type.
    Empty,
    Integer,
    Decimal,
    Double,
    UntypedAtomic,
    /// A non-numeric atomic type: string, boolean, anyURI, date or dateTime.
    OtherAtomic,
    /// Elements, attributes, text or document nodes: their typed value is untyped.
    UntypedNodes,
    /// Comments or processing instructions: their typed value is a string.
    StringNodes,
    /// Nodes of kinds from both groups above, or of any kind.
    Nodes,
    /// Any item, any atomic value, any number.
    Unknown,
}

impl StaticType {
    /// The common super type (`Type.getCommonSuperType`).
    const fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Empty, t) | (t, Self::Empty) => t,
            (Self::Integer, Self::Integer) => Self::Integer,
            (Self::Integer | Self::Decimal, Self::Integer | Self::Decimal) => Self::Decimal,
            (Self::Double, Self::Double) => Self::Double,
            (Self::UntypedAtomic, Self::UntypedAtomic) => Self::UntypedAtomic,
            (Self::OtherAtomic, Self::OtherAtomic) => Self::OtherAtomic,
            (Self::UntypedNodes, Self::UntypedNodes) => Self::UntypedNodes,
            (Self::StringNodes, Self::StringNodes) => Self::StringNodes,
            (
                Self::UntypedNodes | Self::StringNodes | Self::Nodes,
                Self::UntypedNodes | Self::StringNodes | Self::Nodes,
            ) => Self::Nodes,
            _ => Self::Unknown,
        }
    }

    /// The type of the atomized items (`Atomizer`, nodes untyped).
    const fn atomized(self) -> Self {
        match self {
            Self::UntypedNodes => Self::UntypedAtomic,
            Self::StringNodes => Self::OtherAtomic,
            Self::Nodes => Self::Unknown,
            t => t,
        }
    }

    /// The type of an operand of arithmetic, `round`, `abs` or `sum`: atomized,
    /// untyped values converted to doubles.
    const fn numeric(self) -> Self {
        match self.atomized() {
            Self::UntypedAtomic => Self::Double,
            t => t,
        }
    }

    /// The type of `a op b`: the result type of Saxon's calculator for the operand
    /// types (`Calculator.getResultType`), unknown when there is no specific one.
    const fn arithmetic(op: ops::ArithmeticOp, a: Self, b: Self) -> Self {
        let (a, b) = (a.numeric(), b.numeric());
        let idiv = matches!(op, ops::ArithmeticOp::IntegerDivide);
        match (a, b) {
            (Self::Empty, _) | (_, Self::Empty) => Self::Empty,
            (Self::Double, Self::Integer | Self::Decimal | Self::Double)
            | (Self::Integer | Self::Decimal, Self::Double) => {
                if idiv {
                    Self::Integer
                } else {
                    Self::Double
                }
            }
            (Self::Decimal, Self::Integer | Self::Decimal) | (Self::Integer, Self::Decimal) => {
                if idiv {
                    Self::Integer
                } else {
                    Self::Decimal
                }
            }
            (Self::Integer, Self::Integer) => {
                if matches!(op, ops::ArithmeticOp::Divide) {
                    Self::Decimal
                } else {
                    Self::Integer
                }
            }
            _ => Self::Unknown,
        }
    }

    /// The type of the items of a value.
    fn of_items(items: &[Item]) -> Self {
        items.iter().fold(Self::Empty, |t, item| {
            t.union(match item {
                Item::Node(node) => match node.kind() {
                    NodeKind::Comment | NodeKind::ProcessingInstruction => Self::StringNodes,
                    _ => Self::UntypedNodes,
                },
                Item::Atomic(value) => Self::of_atomic(value.atomic_type()),
            })
        })
    }

    const fn of_atomic(t: AtomicType) -> Self {
        match t {
            AtomicType::Integer => Self::Integer,
            AtomicType::Decimal => Self::Decimal,
            AtomicType::Double => Self::Double,
            AtomicType::UntypedAtomic => Self::UntypedAtomic,
            _ => Self::OtherAtomic,
        }
    }

    /// The type of the nodes a node test selects.
    const fn of_test(test: &NodeTest) -> Self {
        match test {
            NodeTest::AnyNode => Self::Nodes,
            NodeTest::Kind(NodeKind::Comment | NodeKind::ProcessingInstruction) => {
                Self::StringNodes
            }
            NodeTest::Kind(_) | NodeTest::Named { .. } => Self::UntypedNodes,
        }
    }

    /// Whether every item of this type is of type `t` (for `. instance of t`).
    const fn subsumed_by(self, t: Self) -> bool {
        matches!(
            (self, t),
            (Self::Integer, Self::Integer | Self::Decimal)
                | (Self::Decimal, Self::Decimal)
                | (Self::Double, Self::Double)
                | (Self::OtherAtomic, Self::OtherAtomic)
                | (Self::UntypedNodes, Self::UntypedNodes)
                | (Self::StringNodes, Self::StringNodes)
        )
    }

    /// Whether every value of this type is of type `other` (`TypeHierarchy.isSubType`):
    /// the empty sequence is of every type, every value of the unknown type.
    const fn is_subtype(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Empty, _)
                | (_, Self::Unknown)
                | (Self::Integer, Self::Integer | Self::Decimal)
                | (Self::Decimal, Self::Decimal)
                | (Self::Double, Self::Double)
                | (Self::UntypedAtomic, Self::UntypedAtomic)
                | (Self::OtherAtomic, Self::OtherAtomic)
                | (Self::UntypedNodes, Self::UntypedNodes | Self::Nodes)
                | (Self::StringNodes, Self::StringNodes | Self::Nodes)
                | (Self::Nodes, Self::Nodes)
        )
    }

    /// The type of `-x` (`NegateExpression`: the primitive type of the operand).
    const fn negated(self) -> Self {
        match self.numeric() {
            t @ (Self::Empty | Self::Integer | Self::Decimal | Self::Double) => t,
            _ => Self::Unknown,
        }
    }
}

/// The static item type of a value at the moments Saxon-HE 12.10 computes it, in an XSLT
/// stylesheet (in a plain expression, only the references to variables and host
/// functions tell them apart).
///
/// * `parsed`: before type checking (`getItemType` of the parsed expression), the type
///   from which Saxon infers the type of a variable (`SourceBinding.getInferredType`).
///   Arithmetic has no calculator yet and is of unknown type, a reference to a range
///   variable, to a host function or to a global variable declared later too, and the
///   context item is of unknown type.
/// * `first`: when an instruction's expression is type-checked on its own
///   (`StyleElement.typeCheck`), variables being of their inferred type. A cast to
///   `xs:decimal` of a value then statically `xs:decimal` is removed for good.
/// * `checked`: when the body of the template or function is type-checked
///   (`XSLTemplate.optimize`), local variables being of the type of their type-checked
///   value (`LetExpression.typeCheck`). A cast chooses its converter here: an argument of
///   `xs:decimal` of type `xs:integer` gets the up-casting converter, one of type
///   `xs:decimal` is returned unchanged, one of unknown type gets no converter (it is
///   chosen at run time); and arithmetic its calculator.
/// * `optimized`: after optimization, which folds the filters of literal sequences and
///   inlines the variables whose value has become a literal: an expression that contains
///   such a literal is type-checked again, so that a cast without a converter then gets
///   the up-casting one if its argument has become a literal integer, and arithmetic
///   chooses its calculator again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Typing {
    parsed: StaticType,
    first: StaticType,
    checked: StaticType,
    optimized: StaticType,
}

impl Default for Typing {
    fn default() -> Self {
        Self::of(StaticType::Unknown)
    }
}

impl Typing {
    const fn of(t: StaticType) -> Self {
        Self {
            parsed: t,
            first: t,
            checked: t,
            optimized: t,
        }
    }

    const fn union(self, other: Self) -> Self {
        Self {
            parsed: self.parsed.union(other.parsed),
            first: self.first.union(other.first),
            checked: self.checked.union(other.checked),
            optimized: self.optimized.union(other.optimized),
        }
    }

    fn map(self, f: impl Fn(StaticType) -> StaticType) -> Self {
        Self {
            parsed: f(self.parsed),
            first: f(self.first),
            checked: f(self.checked),
            optimized: f(self.optimized),
        }
    }

    fn zip(self, other: Self, f: impl Fn(StaticType, StaticType) -> StaticType) -> Self {
        Self {
            parsed: f(self.parsed, other.parsed),
            first: f(self.first, other.first),
            checked: f(self.checked, other.checked),
            optimized: f(self.optimized, other.optimized),
        }
    }

    /// The same, of unknown type before type checking.
    const fn unparsed(self) -> Self {
        Self {
            parsed: StaticType::Unknown,
            ..self
        }
    }

    /// Whether Saxon casts a value of this type to `xs:decimal` with its up-casting
    /// converter: an integer when type-checked, or of unknown type then and an integer
    /// once optimized.
    const fn upcasts_to_decimal(self) -> bool {
        matches!(
            (self.checked.atomized(), self.optimized.atomized()),
            (StaticType::Integer, _) | (StaticType::Unknown, StaticType::Integer)
        )
    }

    /// Whether Saxon removes the cast of a value of this type to `xs:decimal`
    /// (`CastExpression.typeCheck`: same type): a decimal when an instruction's
    /// expression is type-checked or when the body is (the cast is then gone, whatever
    /// is found later), or of unknown type then and a decimal once optimized. This comes
    /// before the up-casting converter: a cast removed when the value was typed
    /// `xs:decimal` stays removed if it is typed `xs:integer` later.
    const fn is_decimal(self) -> bool {
        self.removes_cast_when_checked()
            || matches!(
                (self.checked.atomized(), self.optimized.atomized()),
                (StaticType::Unknown, StaticType::Decimal)
            )
    }

    /// Whether the cast to `xs:decimal` is removed by the time the body is type-checked.
    const fn removes_cast_when_checked(self) -> bool {
        matches!(self.first.atomized(), StaticType::Decimal)
            || matches!(self.checked.atomized(), StaticType::Decimal)
    }

    /// The calculator Saxon chooses for `a op b` (`ArithmeticExpression.typeCheck`,
    /// `Calculator.getCalculator`) from the primitive types of the operands, untyped
    /// values counting as doubles. The types are those once optimized: an expression in
    /// which the optimizer folded something is type-checked again, which chooses the
    /// calculator again (and they are the types when type-checked otherwise).
    fn calculator(op: ops::ArithmeticOp, a: Self, b: Self) -> Calculator {
        use StaticType::{Decimal, Integer};
        let (a, b) = (a.optimized.numeric(), b.optimized.numeric());
        match (op, a, b) {
            (ops::ArithmeticOp::Divide, Integer | Decimal, Decimal)
            | (ops::ArithmeticOp::Divide, Decimal, Integer) => Calculator::DecimalDivide,
            _ => Calculator::Dynamic,
        }
    }
}

/// Statically known properties of a value.
#[derive(Debug, Clone, Copy)]
struct Props {
    max_one: bool,
    kinds: Kinds,
    class: Class,
    /// Nodes in document order without duplicates.
    ordered: bool,
    /// No node is an ancestor of another (only meaningful with `ordered`).
    peer: bool,
    /// The static item type.
    ty: Typing,
    /// Whether it is statically exactly one item.
    count: Count,
    /// Whether Saxon folds it into a literal.
    folding: Folding,
}

/// Whether a value is statically exactly one item (for `sum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Count {
    ExactlyOne,
    Other,
}

impl Count {
    const fn of(one: bool) -> Self {
        if one { Self::ExactlyOne } else { Self::Other }
    }
}

/// When Saxon-HE folds an expression into a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Folding {
    #[default]
    Never,
    /// When optimizing.
    Optimized,
    /// When type checking (and so when optimizing too).
    Checked,
    /// When parsing: literals, unary minus of a literal, sequences of those (and so when
    /// type checking and optimizing too).
    Parsed,
}

impl Props {
    const fn atomic(max_one: bool, class: Class) -> Self {
        Self {
            max_one,
            kinds: Kinds::Atomics,
            class,
            ordered: false,
            peer: false,
            ty: Typing::of(StaticType::Unknown),
            count: Count::Other,
            folding: Folding::Never,
        }
    }

    const BOOLEAN: Self = Self::atomic(true, Class::NotNumeric).typed(StaticType::OtherAtomic);

    const fn unknown(max_one: bool) -> Self {
        Self {
            max_one,
            kinds: Kinds::Unknown,
            class: Class::Unknown,
            ordered: max_one,
            peer: max_one,
            ty: Typing::of(StaticType::Unknown),
            count: Count::Other,
            folding: Folding::Never,
        }
    }

    const fn nodes(max_one: bool, ordered: bool, peer: bool) -> Self {
        Self {
            max_one,
            kinds: Kinds::Nodes,
            class: Class::NotNumeric,
            ordered,
            peer,
            ty: Typing::of(StaticType::Nodes),
            count: Count::Other,
            folding: Folding::Never,
        }
    }

    const fn typed(self, ty: StaticType) -> Self {
        Self {
            ty: Typing::of(ty),
            ..self
        }
    }

    const fn typing(self, ty: Typing) -> Self {
        Self { ty, ..self }
    }

    const fn exactly_one(self, one: bool) -> Self {
        Self {
            count: Count::of(one),
            ..self
        }
    }

    const fn one(&self) -> bool {
        matches!(self.count, Count::ExactlyOne)
    }

    /// Whether Saxon folds it into a literal when type-checking, and when optimizing.
    const fn literal(self, checked: bool, optimized: bool) -> Self {
        Self {
            folding: if checked {
                Folding::Checked
            } else if optimized {
                Folding::Optimized
            } else {
                Folding::Never
            },
            ..self
        }
    }

    const fn folded(self, folding: Folding) -> Self {
        Self { folding, ..self }
    }

    /// A literal once type-checked.
    const fn is_literal(&self) -> bool {
        matches!(self.folding, Folding::Checked | Folding::Parsed)
    }

    /// A literal once optimized.
    const fn folds(&self) -> bool {
        !matches!(self.folding, Folding::Never)
    }

    /// Either of two values (the branches of `if`).
    const fn either(a: Self, b: Self) -> Self {
        Self {
            max_one: a.max_one && b.max_one,
            kinds: if matches!(
                (a.kinds, b.kinds),
                (Kinds::Nodes, Kinds::Nodes)
                    | (Kinds::Atomics, Kinds::Atomics)
                    | (Kinds::Unknown, Kinds::Unknown)
            ) {
                a.kinds
            } else {
                Kinds::Unknown
            },
            class: if matches!((a.class, b.class), (Class::NotNumeric, Class::NotNumeric)) {
                Class::NotNumeric
            } else {
                Class::Unknown
            },
            ordered: a.ordered && b.ordered,
            peer: a.peer && b.peer,
            ty: a.ty.union(b.ty),
            count: Count::of(a.one() && b.one()),
            folding: Folding::Never,
        }
    }
}

/// An expression ready to be evaluated: functions and variables resolved against a
/// static context. It holds no node and can be shared between threads.
#[derive(Debug, Clone)]
pub struct CompiledExpr {
    pub(crate) expr: Expr,
    max_one: bool,
    /// Its static item type, as Saxon infers it.
    ty: Typing,
    /// When Saxon folds it into a literal ([`Folding::Never`] when the folding fails).
    folding: Folding,
    /// Its value when Saxon folds it.
    constant: Option<Arc<[AtomicValue]>>,
}

impl CompiledExpr {
    /// Whether the value is statically known to have at most one item.
    #[must_use]
    pub const fn is_at_most_one(&self) -> bool {
        self.max_one
    }

    /// Whether its value is statically known never to be a number: its static type, as
    /// Saxon infers it once the expression is type-checked, is not numeric (nodes,
    /// untyped, string, boolean, URI or date values, or no item). A predicate with such a
    /// value is never positional: its effective boolean value decides.
    #[must_use]
    pub const fn is_never_numeric(&self) -> bool {
        !matches!(
            self.ty.checked,
            StaticType::Integer | StaticType::Decimal | StaticType::Double | StaticType::Unknown
        )
    }

    /// Whether it is `()`, which Saxon reads as no value for the type of a variable.
    fn is_empty_sequence(&self) -> bool {
        matches!(&self.expr, Expr::Sequence(items) if items.is_empty())
    }
}

/// What is statically known of the value of a variable, or of the result of a host
/// function, as Saxon-HE 12.10 infers it in a stylesheet: its item type at each moment of
/// the compilation and, when Saxon replaces the references to the variable by a literal,
/// its value. A reference compiled with it has that type, and is that literal (the same
/// value as the variable's, which is then context-free).
#[derive(Debug, Clone, Default)]
pub struct ValueType {
    pub(crate) ty: Typing,
    folding: Folding,
    constant: Option<Arc<[AtomicValue]>>,
}

/// What a variable is bound to, for [`ValueType::global_variable`] and
/// [`ValueType::local_variable`].
#[derive(Debug, Clone, Copy)]
pub enum BindingValue<'a> {
    /// The `select` expression, compiled.
    Select(&'a CompiledExpr),
    /// A sequence constructor: a temporary tree without `as`.
    Content,
    /// Neither: the empty string without `as`.
    Absent,
}

/// The item type of a declared sequence type.
fn declared_item_type(declared: &ast::SequenceType) -> StaticType {
    match &declared.item {
        ast::ItemType::Atomic(atomic) => StaticType::of_atomic(atomic_type(atomic.kind)),
        ast::ItemType::Kind(kind) => StaticType::of_test(&kind_test(kind)),
        ast::ItemType::Item => StaticType::Unknown,
    }
}

/// The type of a value of type `actual` declared of type `declared`: the actual type
/// when it is a subtype of the declared one, else the declared one
/// (`SourceBinding.getInferredType`, and the type checking of a variable's value).
fn narrowed(actual: StaticType, declared: Option<StaticType>) -> StaticType {
    match declared {
        Some(d) if !actual.is_subtype(d) => d,
        _ => actual,
    }
}

impl ValueType {
    /// Nothing known: any value.
    #[must_use]
    pub fn unknown() -> Self {
        Self::default()
    }

    /// The type of a parameter (of the stylesheet, of a template, of a function), or of the
    /// result of a function: its declared type (`as`), whatever its default value, any
    /// value without one.
    #[must_use]
    pub fn declared(as_type: Option<&ast::SequenceType>) -> Self {
        Self {
            ty: Typing::of(as_type.map_or(StaticType::Unknown, declared_item_type)),
            ..Self::default()
        }
    }

    /// The type of a global `xsl:variable` (not a parameter). Saxon infers it before type
    /// checking anything (`SourceBinding.getInferredType`): the type of the parsed
    /// `select` expression (arithmetic, a host function call and a reference to a global
    /// declared later are then of unknown type), narrowed to the declared one, or the
    /// declared type when the value is not a subtype of it. A literal `select` that is of
    /// the declared type is a constant: the references are that literal.
    #[must_use]
    pub fn global_variable(value: BindingValue<'_>, as_type: Option<&ast::SequenceType>) -> Self {
        let declared = as_type.map(declared_item_type);
        let select = match value {
            BindingValue::Select(select) => select,
            // A temporary tree (a document node) without `as`.
            BindingValue::Content => {
                return Self {
                    ty: Typing::of(declared.unwrap_or(StaticType::UntypedNodes)),
                    ..Self::default()
                };
            }
            // The empty string without `as`.
            BindingValue::Absent => {
                return Self {
                    ty: Typing::of(declared.unwrap_or(StaticType::OtherAtomic)),
                    ..Self::default()
                };
            }
        };
        let inferred = Self::inferred(select, declared);
        if Self::constant_when_parsed(select, inferred) {
            return Self::constant(select, inferred);
        }
        Self {
            ty: Typing::of(inferred),
            ..Self::default()
        }
    }

    /// The type of a local `xsl:variable`. Saxon gives its references the type inferred
    /// as for a global variable while the instructions are type-checked one by one,
    /// then, when the body is, the type of the type-checked value (narrowed to the
    /// declared type), if it is a subtype of the inferred one (`LetExpression.typeCheck`,
    /// `VariableReference.refineVariableType`). The references are a literal when the
    /// `select` is one when parsed, or once type-checked, or once optimized (the
    /// optimizer then inlines it), if of the declared type.
    #[must_use]
    pub fn local_variable(value: BindingValue<'_>, as_type: Option<&ast::SequenceType>) -> Self {
        let BindingValue::Select(select) = value else {
            return Self::global_variable(value, as_type);
        };
        let declared = as_type.map(declared_item_type);
        let inferred = Self::inferred(select, declared);
        if Self::constant_when_parsed(select, inferred) {
            return Self::constant(select, inferred);
        }
        let of_declared = |t: StaticType| declared.is_none_or(|d| t.is_subtype(d));
        let folding = match select.folding {
            Folding::Parsed | Folding::Checked if of_declared(select.ty.checked) => {
                Folding::Checked
            }
            Folding::Optimized if of_declared(select.ty.optimized) => Folding::Optimized,
            _ => Folding::Never,
        };
        let checked = narrowed(select.ty.checked, declared);
        let refined = if checked.is_subtype(inferred) {
            checked
        } else {
            inferred
        };
        let ty = Typing {
            parsed: inferred,
            first: inferred,
            checked: refined,
            optimized: refined,
        };
        match (folding, &select.constant) {
            (Folding::Checked, Some(constant)) => Self {
                ty: Typing {
                    checked: select.ty.checked,
                    optimized: select.ty.optimized,
                    ..ty
                },
                folding,
                constant: Some(Arc::clone(constant)),
            },
            (Folding::Optimized, Some(constant)) => Self {
                ty: Typing {
                    optimized: select.ty.optimized,
                    ..ty
                },
                folding,
                constant: Some(Arc::clone(constant)),
            },
            _ => Self {
                ty,
                ..Self::default()
            },
        }
    }

    /// The same value, referred to from a declaration that Saxon processes before this
    /// global variable's (one earlier in the stylesheet): the reference is then of
    /// unknown type for the inference of the type of a variable declared there.
    #[must_use]
    pub fn declared_later(&self) -> Self {
        Self {
            ty: self.ty.unparsed(),
            ..self.clone()
        }
    }

    /// The type Saxon infers for a variable before type checking.
    fn inferred(select: &CompiledExpr, declared: Option<StaticType>) -> StaticType {
        if select.is_empty_sequence() {
            // `()`: the declared type, or any.
            return declared.unwrap_or(StaticType::Unknown);
        }
        narrowed(select.ty.parsed, declared)
    }

    /// Whether the references are a literal from the start
    /// (`SourceBinding.getConstantValue`): a literal of the inferred type.
    fn constant_when_parsed(select: &CompiledExpr, inferred: StaticType) -> bool {
        select.folding == Folding::Parsed
            && select.constant.is_some()
            && (select.is_empty_sequence() || select.ty.parsed.is_subtype(inferred))
    }

    /// References that are the literal value of `select` from the start: of the inferred
    /// type before type checking, of the literal's type after.
    fn constant(select: &CompiledExpr, inferred: StaticType) -> Self {
        Self {
            ty: Typing {
                parsed: inferred,
                ..Typing::of(select.ty.checked)
            },
            folding: Folding::Parsed,
            constant: select.constant.clone(),
        }
    }
}

/// Compiles an expression in a static context.
///
/// # Errors
///
/// `XPST0008` for a variable not in scope, `XPST0017` for an unknown function or arity,
/// `XTDE1390` for an invalid `system-property` name, [`ErrorCode::Unsupported`] for a
/// function of the specifications that is not implemented or a literal out of range.
pub fn compile(expr: &ast::Expr, context: &dyn StaticContext) -> Result<CompiledExpr> {
    let mut compiler = Compiler {
        context,
        locals: Vec::new(),
        focus: Typing::of(StaticType::Unknown),
        repeated: 0,
    };
    let (expr, props) = compiler.expr(expr)?;
    let constant = if props.folds() {
        folded_values(&expr).map(Arc::from)
    } else {
        None
    };
    Ok(CompiledExpr {
        expr,
        max_one: props.max_one,
        ty: props.ty,
        folding: if constant.is_some() {
            props.folding
        } else {
            Folding::Never
        },
        constant,
    })
}

struct Compiler<'a> {
    context: &'a dyn StaticContext,
    /// The range variables in scope, innermost last, with their static item type.
    locals: Vec<(QName, Typing)>,
    /// The static type of the context item.
    focus: Typing,
    /// How many operands evaluated repeatedly enclose the expression being compiled
    /// (Saxon's looping operands: a predicate, a path step after the first, the return
    /// clause of `for`, the `satisfies` clause, a binding sequence after the first): a
    /// reference to a host variable inside one is in a loop
    /// ([`StaticContext::variable_reference`]).
    repeated: u32,
}

/// The type of the value of an expression Saxon folds into a literal, evaluated as Saxon
/// does at compile time, or `None` when the evaluation fails (Saxon then keeps the
/// expression, and reports the error only if it is evaluated).
fn folded_type(expr: &Expr) -> Option<StaticType> {
    folded_items(expr).map(|items| StaticType::of_items(&items))
}

/// The value of an expression Saxon folds into a literal, evaluated as Saxon does at
/// compile time; context-free, so the value it has at run time too.
fn folded_items(expr: &Expr) -> Option<Vec<Item>> {
    // Only literals, arithmetic and casts of literals, and filters of literal sequences
    // whose predicates depend on the focus only are folded: no clock is read, any does.
    let dc = DynamicContext::new(&NoHost, Clock::from_unix_millis(0, 0).ok()?);
    let compiled = CompiledExpr {
        expr: expr.clone(),
        max_one: false,
        ty: Typing::default(),
        folding: Folding::Never,
        constant: None,
    };
    compiled.evaluate(&dc, &Context::new()).ok()
}

/// The atomic values of an expression Saxon folds into a literal (`None` when the
/// evaluation fails, or for a node, which no folded expression gives).
fn folded_values(expr: &Expr) -> Option<Vec<AtomicValue>> {
    folded_items(expr)?
        .into_iter()
        .map(|item| match item {
            Item::Atomic(value) => Some(value),
            Item::Node(_) => None,
        })
        .collect()
}

/// Whether an expression refers to a variable or a host function anywhere
/// (`ExpressionTool.refersToVariableOrFunction`).
fn refers_to_variable_or_function(expr: &Expr) -> bool {
    let any = |items: &[Expr]| items.iter().any(refers_to_variable_or_function);
    let preds = |predicates: &[Predicate]| {
        predicates
            .iter()
            .any(|p| refers_to_variable_or_function(&p.expr))
    };
    match expr {
        Expr::Local(_) | Expr::External(_) | Expr::HostCall { .. } => true,
        Expr::Literal(_) | Expr::ContextItem | Expr::Root => false,
        Expr::Call { args, .. } | Expr::Sequence(args) => any(args),
        Expr::Filter { base, predicates } => {
            refers_to_variable_or_function(base) || preds(predicates)
        }
        Expr::Step(step) => preds(&step.predicates),
        Expr::Path { lhs, rhs, .. }
        | Expr::Union { lhs, rhs, .. }
        | Expr::Arithmetic { lhs, rhs, .. }
        | Expr::Range(lhs, rhs)
        | Expr::GeneralComparison { lhs, rhs, .. }
        | Expr::ValueComparison { lhs, rhs, .. }
        | Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::For {
            sequence: lhs,
            body: rhs,
        }
        | Expr::Quantified {
            sequence: lhs,
            satisfies: rhs,
            ..
        } => refers_to_variable_or_function(lhs) || refers_to_variable_or_function(rhs),
        Expr::Negate(e)
        | Expr::InstanceOf { operand: e, .. }
        | Expr::Castable { operand: e, .. }
        | Expr::Cast { operand: e, .. } => refers_to_variable_or_function(e),
        Expr::If {
            condition,
            then,
            otherwise,
        } => {
            refers_to_variable_or_function(condition)
                || refers_to_variable_or_function(then)
                || refers_to_variable_or_function(otherwise)
        }
    }
}

/// A filter expression, its base and predicates compiled.
fn filter_of(
    base: Expr,
    props: Props,
    predicates: Vec<Predicate>,
    ast_predicates: &[ast::Expr],
) -> (Expr, Props) {
    let positional = predicates
        .iter()
        .any(|p| matches!(p.kind, PredicateKind::Position(_)));
    // `E[. instance of T]` has type T, unless the test is always true.
    let ty = ast_predicates.iter().fold(props.ty, |ty, p| match p {
        ast::Expr::InstanceOf { operand, target }
            if matches!(**operand, ast::Expr::ContextItem) =>
        {
            let tested = match &target.item {
                ast::ItemType::Atomic(atomic) => StaticType::of_atomic(atomic_type(atomic.kind)),
                ast::ItemType::Kind(kind) => StaticType::of_test(&kind_test(kind)),
                ast::ItemType::Item => StaticType::Unknown,
            };
            // Before type checking, `FilterExpression.getItemType` gives T.
            Typing {
                parsed: tested,
                ..ty.map(|t| if t.subsumed_by(tested) { t } else { tested })
            }
        }
        _ => ty,
    });
    // The optimizer folds the filter of a literal sequence (not a range)
    // when every predicate is `[1]` (`FirstItemExpression`), or when none
    // is positional (numeric, or reading the position or the size) and
    // each depends on the focus only (`tryEarlyEvaluation`). Other
    // positional predicates are rewritten and not folded, and so is `[1]`
    // after another predicate.
    let first_items = predicates
        .iter()
        .all(|p| p.kind == PredicateKind::Position(Some(1)));
    let early = predicates.iter().all(|p| {
        p.kind == PredicateKind::Boolean
            && !calls_focus(&p.expr, true)
            && !refers_to_variable_or_function(&p.expr)
            && !depends_on_more_than_focus(&p.expr)
    });
    let folds = props.folds() && !matches!(base, Expr::Range(..)) && (first_items || early);
    let compiled = Expr::Filter {
        base: boxed(base),
        predicates,
    };
    let ty = match folds.then(|| folded_type(&compiled)).flatten() {
        Some(value) => Typing {
            optimized: value,
            ..ty
        },
        None => ty,
    };
    let props = Props {
        max_one: props.max_one || positional,
        count: Count::Other,
        ..props
    }
    .typing(ty)
    .literal(false, folds);
    (compiled, props)
}

/// A call to a built-in function, its arguments compiled.
/// The timezone argument of `adjust-date(Time)-to-timezone`: `()`, or `xs:dayTimeDuration` of a
/// literal in hours and minutes.
fn timezone_argument(arg: &ast::Expr) -> Result<Option<i16>> {
    let minutes = match arg {
        ast::Expr::Sequence(items) if items.is_empty() => return Ok(None),
        ast::Expr::FunctionCall { name, args }
            if name.local.as_str() == "dayTimeDuration"
                && name.namespace.as_deref() == Some(einvoice_xpath::XS_NAMESPACE) =>
        {
            match args.as_slice() {
                [ast::Expr::Literal(ast::Literal::String(text))] => offset_minutes(text.trim()),
                _ => None,
            }
        }
        _ => None,
    };
    match minutes {
        Some(minutes) => Ok(Some(minutes)),
        None => err(
            ErrorCode::Unsupported,
            "a timezone that is neither () nor a literal xs:dayTimeDuration within 14 hours",
        ),
    }
}

/// `PT4H`, `-PT3H30M`: minutes, at most 14 hours either way.
fn offset_minutes(text: &str) -> Option<i16> {
    let (sign, text) = text.strip_prefix('-').map_or((1, text), |rest| (-1, rest));
    let time = text.strip_prefix("PT")?;
    let (hours, rest) = time.split_once('H').unwrap_or(("0", time));
    let minutes = if rest.is_empty() && time.ends_with('H') {
        "0"
    } else {
        rest.strip_suffix('M')?
    };
    let number = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse::<i16>().ok())?
    };
    let total = number(hours)?.checked_mul(60)?.checked_add(number(minutes)?)?;
    (total <= 14 * 60).then_some(sign * total)
}

fn builtin_call(
    builtin: Builtin,
    mut data: CallData,
    compiled: Vec<Expr>,
    arg_props: &[Props],
) -> (Expr, Props) {
    let many = builtin.returns_many();
    let props = match builtin.returns() {
        Returns::Boolean => Props::BOOLEAN,
        Returns::NonNumeric => {
            Props::atomic(!many, Class::NotNumeric).typed(StaticType::OtherAtomic)
        }
        Returns::Atomic => Props::atomic(!many, Class::Unknown),
        Returns::Nodes => Props::nodes(!many, !many, !many),
        Returns::Items => Props::unknown(!many),
    };
    let first = arg_props.first().copied();
    let at = |moment: fn(Typing) -> StaticType| {
        call_type(builtin, first.map(|p| (moment(p.ty), p.one())))
            .unwrap_or_else(|| moment(props.ty))
    };
    let mut ty = Typing {
        parsed: at(|t| t.parsed),
        first: at(|t| t.first),
        checked: at(|t| t.checked),
        optimized: at(|t| t.optimized),
    };
    let constructor = matches!(
        builtin,
        Builtin::XsDecimal | Builtin::XsDate | Builtin::XsInteger | Builtin::XsString
    );
    let one = if constructor {
        first.is_some_and(|p| p.one())
    } else {
        builtin.exactly_one()
    };
    if builtin == Builtin::XsDecimal
        && let Some(arg) = first
    {
        if arg.ty.is_decimal() {
            // The cast is gone: from then on, what contains it sees its argument.
            data = CallData::Unchanged;
            if arg.ty.removes_cast_when_checked() {
                ty.checked = arg.ty.checked;
            }
            ty.optimized = arg.ty.optimized;
        } else if arg.ty.upcasts_to_decimal() {
            data = CallData::Upcast;
        }
    }
    // A cast of a literal is folded (other calls are not: no `CONSTANT_FOLDING`).
    let props = props.typing(ty).exactly_one(one).literal(
        constructor && first.is_some_and(|p| p.is_literal()),
        constructor && first.is_some_and(|p| p.folds()),
    );
    (
        Expr::Call {
            function: builtin,
            args: compiled,
            data,
        },
        props,
    )
}

/// A compiled predicate.
fn predicate_of(expr: Expr, props: Props) -> Predicate {
    let kind = match &expr {
        Expr::Literal(AtomicValue::Integer(n)) => PredicateKind::Position(
            n.to_i64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0),
        ),
        _ if props.class == Class::NotNumeric => PredicateKind::Boolean,
        _ => PredicateKind::Dynamic,
    };
    let uses_last = calls_focus(&expr, false);
    Predicate {
        expr,
        kind,
        uses_last,
    }
}

/// What a path starts from: the root for `/`, nothing for a relative path.
fn path_root(start: ast::PathStart) -> Option<(Expr, Props)> {
    match start {
        ast::PathStart::Root => Some((
            Expr::Root,
            Props::nodes(true, true, true)
                .typed(StaticType::UntypedNodes)
                .exactly_one(true),
        )),
        ast::PathStart::Relative => None,
    }
}

/// The steps compiled so far followed by `rhs`.
fn join(acc: Option<(Expr, Props)>, (rhs, rhs_props): (Expr, Props)) -> (Expr, Props) {
    match acc {
        None => (rhs, rhs_props),
        Some((lhs, lhs_props)) => Compiler::slash(lhs, lhs_props, rhs, rhs_props),
    }
}

/// An axis step, its predicates compiled.
fn axis_step_of(
    axis: NodeAxis,
    test: NodeTest,
    ty: StaticType,
    predicates: Vec<Predicate>,
) -> (Expr, Props) {
    let props = step_props(axis, &test, &predicates).typed(ty);
    (
        Expr::Step(Box::new(Step {
            axis,
            test,
            predicates,
        })),
        props,
    )
}

fn boxed(e: Expr) -> Box<Expr> {
    Box::new(e)
}

fn comparison_op(kind: ast::CompareKind) -> ops::ComparisonOp {
    match kind {
        ast::CompareKind::Eq => ops::ComparisonOp::Equal,
        ast::CompareKind::Ne => ops::ComparisonOp::NotEqual,
        ast::CompareKind::Lt => ops::ComparisonOp::Less,
        ast::CompareKind::Le => ops::ComparisonOp::LessOrEqual,
        ast::CompareKind::Gt => ops::ComparisonOp::Greater,
        ast::CompareKind::Ge => ops::ComparisonOp::GreaterOrEqual,
    }
}

fn arithmetic_op(op: ast::ArithmeticOp) -> ops::ArithmeticOp {
    match op {
        ast::ArithmeticOp::Add => ops::ArithmeticOp::Add,
        ast::ArithmeticOp::Subtract => ops::ArithmeticOp::Subtract,
        ast::ArithmeticOp::Multiply => ops::ArithmeticOp::Multiply,
        ast::ArithmeticOp::Divide => ops::ArithmeticOp::Divide,
        ast::ArithmeticOp::IntegerDivide => ops::ArithmeticOp::IntegerDivide,
        ast::ArithmeticOp::Modulo => ops::ArithmeticOp::Modulo,
    }
}

pub(crate) const fn atomic_type(kind: AtomicKind) -> AtomicType {
    match kind {
        AtomicKind::String => AtomicType::String,
        AtomicKind::AnyUri => AtomicType::AnyUri,
        AtomicKind::Boolean => AtomicType::Boolean,
        AtomicKind::Integer => AtomicType::Integer,
        AtomicKind::Decimal => AtomicType::Decimal,
        AtomicKind::Date => AtomicType::Date,
        AtomicKind::Time => AtomicType::Time,
    }
}

fn node_axis(axis: ast::Axis) -> NodeAxis {
    match axis {
        ast::Axis::Child => NodeAxis::Child,
        ast::Axis::Attribute => NodeAxis::Attribute,
        ast::Axis::SelfAxis => NodeAxis::SelfAxis,
        ast::Axis::Descendant => NodeAxis::Descendant,
        ast::Axis::DescendantOrSelf => NodeAxis::DescendantOrSelf,
        ast::Axis::FollowingSibling => NodeAxis::FollowingSibling,
        ast::Axis::Parent => NodeAxis::Parent,
        ast::Axis::Ancestor => NodeAxis::Ancestor,
        ast::Axis::AncestorOrSelf => NodeAxis::AncestorOrSelf,
        ast::Axis::PrecedingSibling => NodeAxis::PrecedingSibling,
        ast::Axis::Preceding => NodeAxis::Preceding,
    }
}

fn name_match(name: Option<&NameOrWildcard>) -> NameMatch {
    match name {
        None | Some(NameOrWildcard::Wildcard) => NameMatch::Any,
        Some(NameOrWildcard::Name(q)) => NameMatch::Exact {
            namespace: q.namespace.clone(),
            local: q.local.clone(),
        },
    }
}

/// The node test of a kind test.
pub(crate) fn kind_test(test: &KindTest) -> NodeTest {
    match test {
        KindTest::AnyKind => NodeTest::AnyNode,
        KindTest::Text => NodeTest::Kind(NodeKind::Text),
        KindTest::Comment => NodeTest::Kind(NodeKind::Comment),
        KindTest::ProcessingInstruction => NodeTest::Kind(NodeKind::ProcessingInstruction),
        KindTest::Element(name) => NodeTest::Named {
            kind: NodeKind::Element,
            name: name_match(name.as_ref()),
        },
        KindTest::Attribute(name) => NodeTest::Named {
            kind: NodeKind::Attribute,
            name: name_match(name.as_ref()),
        },
    }
}

fn node_test(test: &ast::NodeTest, axis: NodeAxis) -> NodeTest {
    let principal = if axis == NodeAxis::Attribute {
        NodeKind::Attribute
    } else {
        NodeKind::Element
    };
    match test {
        ast::NodeTest::Kind(kind) => kind_test(kind),
        ast::NodeTest::Name(name) => NodeTest::Named {
            kind: principal,
            name: match name {
                NameTest::Name(q) => NameMatch::Exact {
                    namespace: q.namespace.clone(),
                    local: q.local.clone(),
                },
                NameTest::Any => NameMatch::Any,
                NameTest::AnyLocal { namespace, .. } => NameMatch::Namespace(namespace.clone()),
                NameTest::AnyNamespace { local } => NameMatch::Local(local.clone()),
            },
        },
    }
}

/// Whether an expression calls `last()` (or, with `position`, `position()`) anywhere.
/// Conservative: a call inside a nested focus counts too.
fn calls_focus(expr: &Expr, position: bool) -> bool {
    let any = |items: &[Expr]| items.iter().any(|e| calls_focus(e, position));
    let preds =
        |predicates: &[Predicate]| predicates.iter().any(|p| calls_focus(&p.expr, position));
    match expr {
        Expr::Literal(_) | Expr::ContextItem | Expr::Root | Expr::Local(_) | Expr::External(_) => {
            false
        }
        Expr::Call { function, args, .. } => {
            *function == Builtin::Last || (position && *function == Builtin::Position) || any(args)
        }
        Expr::HostCall { args, .. } => args.iter().any(|a| calls_focus(&a.expr, position)),
        Expr::Sequence(args) => any(args),
        Expr::Filter { base, predicates } => calls_focus(base, position) || preds(predicates),
        Expr::Step(step) => preds(&step.predicates),
        Expr::Path { lhs, rhs, .. }
        | Expr::Union { lhs, rhs, .. }
        | Expr::Arithmetic { lhs, rhs, .. }
        | Expr::Range(lhs, rhs)
        | Expr::GeneralComparison { lhs, rhs, .. }
        | Expr::ValueComparison { lhs, rhs, .. }
        | Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::For {
            sequence: lhs,
            body: rhs,
        }
        | Expr::Quantified {
            sequence: lhs,
            satisfies: rhs,
            ..
        } => calls_focus(lhs, position) || calls_focus(rhs, position),
        Expr::Negate(e)
        | Expr::InstanceOf { operand: e, .. }
        | Expr::Castable { operand: e, .. }
        | Expr::Cast { operand: e, .. } => calls_focus(e, position),
        Expr::If {
            condition,
            then,
            otherwise,
        } => {
            calls_focus(condition, position)
                || calls_focus(then, position)
                || calls_focus(otherwise, position)
        }
    }
}

/// The axis of an expression used as a path step, if it is an axis step (`.` counts as
/// `self::node()`).
fn step_axis(expr: &Expr) -> Option<NodeAxis> {
    match expr {
        Expr::Step(step) => Some(step.axis),
        Expr::ContextItem => Some(NodeAxis::SelfAxis),
        _ => None,
    }
}

/// Whether `lhs/rhs` yields nodes in document order without duplicates when `lhs` does.
fn path_is_ordered(lhs: Props, axis: NodeAxis) -> bool {
    if lhs.max_one {
        // A step from one node: axis results are delivered in document order.
        return true;
    }
    if !lhs.ordered {
        return false;
    }
    match axis {
        NodeAxis::Attribute | NodeAxis::SelfAxis => true,
        NodeAxis::Child | NodeAxis::Descendant | NodeAxis::DescendantOrSelf => lhs.peer,
        _ => false,
    }
}

/// Properties of an axis step from a single node.
fn step_props(axis: NodeAxis, test: &NodeTest, predicates: &[Predicate]) -> Props {
    let positional = predicates
        .iter()
        .any(|p| matches!(p.kind, PredicateKind::Position(_)));
    let one_attribute = axis == NodeAxis::Attribute
        && matches!(
            test,
            NodeTest::Named {
                name: NameMatch::Exact { .. },
                ..
            }
        );
    let max_one =
        positional || one_attribute || matches!(axis, NodeAxis::SelfAxis | NodeAxis::Parent);
    let peer = max_one
        || matches!(
            axis,
            NodeAxis::Child
                | NodeAxis::Attribute
                | NodeAxis::FollowingSibling
                | NodeAxis::PrecedingSibling
        );
    Props::nodes(max_one, true, peer)
}

/// A path step as the compiler sees it: a step of the syntax tree, or `//name` merged
/// into one `descendant::name` step.
#[derive(Clone, Copy)]
enum PathStep<'a> {
    Ast(&'a ast::Step),
    Descendant(&'a ast::AxisStep),
}

impl Compiler<'_> {
    /// Compiles `expr`. One function per form compiles it, so that the recursion over a
    /// deep expression holds, at each level, only what that level's form needs (the call
    /// stack of a debug build keeps every local of a function).
    fn expr(&mut self, expr: &ast::Expr) -> Result<(Expr, Props)> {
        match expr {
            ast::Expr::Literal(literal) => literal_value(literal),
            ast::Expr::VarRef(name) => self.variable(name),
            ast::Expr::ContextItem => Ok((
                Expr::ContextItem,
                Props::unknown(true)
                    .typing(self.focus.unparsed())
                    .exactly_one(true),
            )),
            ast::Expr::FunctionCall { name, args } => self.call(name, args),
            ast::Expr::Sequence(items) => self.sequence(items),
            ast::Expr::Filter { base, predicates } => self.filter(base, predicates),
            ast::Expr::Path(path) => self.path(path),
            ast::Expr::Negate(operand) => self.negate(operand),
            ast::Expr::Castable { operand, target } => self.castable(operand, target),
            ast::Expr::Cast { operand, target } => self.cast(operand, target),
            ast::Expr::InstanceOf { operand, target } => self.instance_of(operand, target),
            ast::Expr::Union(lhs, rhs) => self.union(lhs, rhs),
            ast::Expr::Arithmetic { op, lhs, rhs } => self.arithmetic(*op, lhs, rhs),
            ast::Expr::Range(lhs, rhs) => self.range(lhs, rhs),
            ast::Expr::Comparison { op, lhs, rhs } => self.comparison(*op, lhs, rhs),
            ast::Expr::And(lhs, rhs) => self.and_or(true, lhs, rhs),
            ast::Expr::Or(lhs, rhs) => self.and_or(false, lhs, rhs),
            ast::Expr::If {
                condition,
                then,
                otherwise,
            } => self.if_expr(condition, then, otherwise),
            ast::Expr::For { bindings, body } => self.for_expr(bindings, body),
            ast::Expr::Quantified {
                quantifier,
                bindings,
                satisfies,
            } => self.quantified(*quantifier == ast::Quantifier::Every, bindings, satisfies),
        }
    }

    /// `base[predicates]...`
    fn filter(&mut self, base: &ast::Expr, ast_predicates: &[ast::Expr]) -> Result<(Expr, Props)> {
        let (base, props) = self.expr(base)?;
        let predicates = self.step_predicates(props.ty, ast_predicates)?;
        Ok(filter_of(base, props, predicates, ast_predicates))
    }
    /// `-operand`
    fn negate(&mut self, operand: &ast::Expr) -> Result<(Expr, Props)> {
        let (operand, p) = self.expr(operand)?;
        // The parser folds the negation of a literal; of anything else, it makes
        // arithmetic (`0 - x`), of unknown type until type-checked.
        let ty = p.ty.map(StaticType::negated);
        let ty = if p.folding == Folding::Parsed {
            ty
        } else {
            ty.unparsed()
        };
        Ok((
            Expr::Negate(boxed(operand)),
            Props::atomic(true, Class::Unknown)
                .typing(ty)
                .exactly_one(p.one())
                .folded(p.folding),
        ))
    }

    /// `operand castable as target`
    fn castable(&mut self, operand: &ast::Expr, target: &ast::SingleType) -> Result<(Expr, Props)> {
        let (operand, _) = self.expr(operand)?;
        Ok((
            Expr::Castable {
                operand: boxed(operand),
                target: atomic_type(target.atomic.kind),
                allows_empty: target.allows_empty,
            },
            Props::BOOLEAN.exactly_one(true),
        ))
    }

    /// `operand cast as target`, as the constructor functions, which Saxon-HE 12.10
    /// compiles to the same `CastExpression` with the empty sequence allowed.
    fn cast(&mut self, operand: &ast::Expr, target: &ast::SingleType) -> Result<(Expr, Props)> {
        let (operand, p) = self.expr(operand)?;
        let atomic = atomic_type(target.atomic.kind);
        let class = if matches!(atomic, AtomicType::Integer | AtomicType::Decimal) {
            Class::Unknown
        } else {
            Class::NotNumeric
        };
        Ok((
            Expr::Cast {
                operand: boxed(operand),
                target: atomic,
                allows_empty: target.allows_empty,
                upcast: atomic == AtomicType::Decimal && p.ty.upcasts_to_decimal(),
            },
            Props::atomic(true, class)
                .typed(StaticType::of_atomic(atomic))
                .exactly_one(!target.allows_empty || p.one())
                .literal(p.is_literal(), p.folds()),
        ))
    }

    /// `operand instance of target`
    fn instance_of(
        &mut self,
        operand: &ast::Expr,
        target: &ast::SequenceType,
    ) -> Result<(Expr, Props)> {
        let (operand, _) = self.expr(operand)?;
        let item = match &target.item {
            ast::ItemType::Atomic(atomic) => ItemTest::Atomic(atomic_type(atomic.kind)),
            ast::ItemType::Kind(kind) => ItemTest::Node(kind_test(kind)),
            ast::ItemType::Item => ItemTest::Any,
        };
        Ok((
            Expr::InstanceOf {
                operand: boxed(operand),
                item,
                occurrence: target.occurrence,
            },
            Props::BOOLEAN.exactly_one(true),
        ))
    }

    /// `lhs | rhs`
    fn union(&mut self, lhs: &ast::Expr, rhs: &ast::Expr) -> Result<(Expr, Props)> {
        let (lhs, lp) = self.expr(lhs)?;
        let (rhs, rp) = self.expr(rhs)?;
        Ok((
            Expr::Union {
                lhs: boxed(lhs),
                rhs: boxed(rhs),
                lhs_ordered: lp.ordered && lp.kinds == Kinds::Nodes,
                rhs_ordered: rp.ordered && rp.kinds == Kinds::Nodes,
            },
            Props::nodes(false, true, false).typing(lp.ty.union(rp.ty)),
        ))
    }

    /// `lhs op rhs` for `+ - * div idiv mod`
    fn arithmetic(
        &mut self,
        op: ast::ArithmeticOp,
        lhs: &ast::Expr,
        rhs: &ast::Expr,
    ) -> Result<(Expr, Props)> {
        let op = arithmetic_op(op);
        let (lhs, lp) = self.expr(lhs)?;
        let (rhs, rp) = self.expr(rhs)?;
        let compiled = Expr::Arithmetic {
            op,
            lhs: boxed(lhs),
            rhs: boxed(rhs),
            calculator: Typing::calculator(op, lp.ty, rp.ty),
        };
        // Before type checking, arithmetic has no calculator: of unknown type.
        let mut ty = lp
            .ty
            .zip(rp.ty, |a, b| StaticType::arithmetic(op, a, b))
            .unparsed();
        // Arithmetic on two literals is folded when type-checked (and, after
        // optimization, on two operands folded by then), unless it fails.
        let (mut literal, mut folds) = (false, false);
        if lp.folds()
            && rp.folds()
            && let Some(value) = folded_type(&compiled)
        {
            literal = lp.is_literal() && rp.is_literal();
            folds = true;
            ty.optimized = value;
            if literal {
                ty.first = value;
                ty.checked = value;
            }
        }
        Ok((
            compiled,
            Props::atomic(true, Class::Unknown)
                .typing(ty)
                .exactly_one(lp.one() && rp.one())
                .literal(literal, folds),
        ))
    }

    /// `lhs to rhs`
    fn range(&mut self, lhs: &ast::Expr, rhs: &ast::Expr) -> Result<(Expr, Props)> {
        let (lhs, _) = self.expr(lhs)?;
        let (rhs, _) = self.expr(rhs)?;
        Ok((
            Expr::Range(boxed(lhs), boxed(rhs)),
            Props::atomic(false, Class::Unknown).typed(StaticType::Integer),
        ))
    }

    /// `lhs and rhs` (`and` true) or `lhs or rhs`
    fn and_or(&mut self, and: bool, lhs: &ast::Expr, rhs: &ast::Expr) -> Result<(Expr, Props)> {
        let (l, _) = self.expr(lhs)?;
        let (r, _) = self.expr(rhs)?;
        let e = if and {
            Expr::And(boxed(l), boxed(r))
        } else {
            Expr::Or(boxed(l), boxed(r))
        };
        Ok((e, Props::BOOLEAN.exactly_one(true)))
    }

    /// `if (condition) then then else otherwise`: not folded, even with a literal
    /// condition (the optimizer option `CONSTANT_FOLDING` is off in Saxon-HE).
    fn if_expr(
        &mut self,
        condition: &ast::Expr,
        then: &ast::Expr,
        otherwise: &ast::Expr,
    ) -> Result<(Expr, Props)> {
        let (condition, _) = self.expr(condition)?;
        let (then, a) = self.expr(then)?;
        let (otherwise, b) = self.expr(otherwise)?;
        Ok((
            Expr::If {
                condition: boxed(condition),
                then: boxed(then),
                otherwise: boxed(otherwise),
            },
            Props::either(a, b),
        ))
    }

    /// `for $v in ... return body`
    fn for_expr(&mut self, bindings: &[ast::Binding], body: &ast::Expr) -> Result<(Expr, Props)> {
        let sequences = self.bind(bindings)?;
        let body = self.expr(body);
        self.unbind(bindings.len());
        let (body, props) = body?;
        let expr = sequences
            .into_iter()
            .rev()
            .fold(body, |body, sequence| Expr::For {
                sequence: boxed(sequence),
                body: boxed(body),
            });
        let props = Props {
            kinds: props.kinds,
            ..Props::unknown(false)
        }
        .typing(props.ty);
        Ok((expr, props))
    }

    /// `some` (`every` false) or `every` `$v in ... satisfies satisfies`
    fn quantified(
        &mut self,
        every: bool,
        bindings: &[ast::Binding],
        satisfies: &ast::Expr,
    ) -> Result<(Expr, Props)> {
        if bindings.is_empty() {
            return err(ErrorCode::Internal, "quantified expression without binding");
        }
        let sequences = self.bind(bindings)?;
        let satisfies = self.expr(satisfies);
        self.unbind(bindings.len());
        let (satisfies, _) = satisfies?;
        let expr = sequences
            .into_iter()
            .rev()
            .fold(satisfies, |satisfies, sequence| Expr::Quantified {
                every,
                sequence: boxed(sequence),
                satisfies: boxed(satisfies),
            });
        Ok((expr, Props::BOOLEAN))
    }

    /// Compiles the binding sequences of a `for`, `some` or `every` (`for $a in A, $b in
    /// B return E` is `for $a in A return for $b in B return E`), each binding in scope
    /// of the next ones: each binding after the first is evaluated once per item of the
    /// one before, and so is the body, which [`Compiler::unbind`] must follow.
    fn bind(&mut self, bindings: &[ast::Binding]) -> Result<Vec<Expr>> {
        let mut sequences = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let (sequence, p) = match self.expr(&binding.sequence) {
                Ok(compiled) => compiled,
                Err(e) => {
                    self.unbind(sequences.len());
                    return Err(e);
                }
            };
            self.locals
                .push((binding.variable.clone(), p.ty.unparsed()));
            self.repeated += 1;
            sequences.push(sequence);
        }
        Ok(sequences)
    }

    /// Out of the scope of `count` bindings, after the body (see [`Compiler::bind`]).
    fn unbind(&mut self, count: usize) {
        let loops = u32::try_from(count).unwrap_or(u32::MAX);
        self.repeated = self.repeated.saturating_sub(loops);
        self.locals
            .truncate(self.locals.len().saturating_sub(count));
    }

    fn variable(&self, name: &QName) -> Result<(Expr, Props)> {
        if let Some((depth, (_, ty))) = self
            .locals
            .iter()
            .rev()
            .enumerate()
            .find(|(_, (local, _))| local.same_expanded_name(name))
        {
            return Ok((
                Expr::Local(depth),
                Props::unknown(true).typing(*ty).exactly_one(true),
            ));
        }
        match self.context.variable_reference(name, self.repeated > 0) {
            Some(info) => Ok(reference(&info)),
            None => err(
                ErrorCode::Xpst0008,
                format!("Variable ${name} has not been declared"),
            ),
        }
    }

    fn sequence(&mut self, items: &[ast::Expr]) -> Result<(Expr, Props)> {
        let mut compiled = Vec::with_capacity(items.len());
        let mut props: Option<Props> = None;
        let (mut all_parsed, mut all_fold) = (true, true);
        for item in items {
            let (e, p) = self.expr(item)?;
            let atomic = p.kinds == Kinds::Atomics;
            all_parsed &= atomic && p.folding == Folding::Parsed;
            all_fold &= atomic && p.folds();
            compiled.push(e);
            props = Some(props.map_or(p, |q| Props::either(q, p)));
        }
        let props = match props {
            // `()` and a sequence of literals are literals once parsed (`Block.simplify`);
            // a sequence of values that are all literals later is merged into one when
            // optimized (`Block.optimize`).
            None => Props::atomic(true, Class::NotNumeric)
                .typed(StaticType::Empty)
                .folded(Folding::Parsed),
            Some(p) => Props {
                max_one: false,
                ordered: false,
                peer: false,
                count: Count::Other,
                ..p
            }
            .folded(if all_parsed {
                Folding::Parsed
            } else if all_fold {
                Folding::Optimized
            } else {
                Folding::Never
            }),
        };
        Ok((Expr::Sequence(compiled), props))
    }

    fn comparison(
        &mut self,
        op: ast::ComparisonOp,
        lhs: &ast::Expr,
        rhs: &ast::Expr,
    ) -> Result<(Expr, Props)> {
        let (l, lp) = self.expr(lhs)?;
        let (r, rp) = self.expr(rhs)?;
        let props = Props::BOOLEAN
            .exactly_one(matches!(op, ast::ComparisonOp::General(_)) || (lp.one() && rp.one()));
        let e = match op {
            ast::ComparisonOp::General(kind) => Expr::GeneralComparison {
                op: comparison_op(kind),
                lhs: boxed(l),
                rhs: boxed(r),
                strategy: match (lp.max_one, rp.max_one) {
                    (true, true) => CompareStrategy::OneToOne,
                    (_, true) => CompareStrategy::ManyToOne,
                    (true, false) => CompareStrategy::OneToMany,
                    (false, false) => CompareStrategy::ManyToMany,
                },
            },
            ast::ComparisonOp::Value(kind) => Expr::ValueComparison {
                op: comparison_op(kind),
                lhs: boxed(l),
                rhs: boxed(r),
            },
        };
        Ok((e, props))
    }

    fn predicates(&mut self, predicates: &[ast::Expr]) -> Result<Vec<Predicate>> {
        let mut compiled = Vec::with_capacity(predicates.len());
        for predicate in predicates {
            let (expr, props) = self.expr(predicate)?;
            compiled.push(predicate_of(expr, props));
        }
        Ok(compiled)
    }

    /// The predicates of a step whose items have static type `focus`, evaluated once
    /// per item.
    fn step_predicates(
        &mut self,
        focus: Typing,
        predicates: &[ast::Expr],
    ) -> Result<Vec<Predicate>> {
        let outer = std::mem::replace(&mut self.focus, focus);
        self.repeated += 1;
        let compiled = self.predicates(predicates);
        self.repeated -= 1;
        self.focus = outer;
        compiled
    }

    /// Whether Saxon evaluates an argument of a user function call before the call: it
    /// calls `current()`, `position()` or `last()` (the latter two at the focus of the
    /// call), or a host function.
    fn argument_is_eager(&self, arg: &ast::Expr) -> bool {
        self.depends_on_call_focus(arg, true)
    }

    fn depends_on_call_focus(&self, expr: &ast::Expr, outer: bool) -> bool {
        let at = |e: &ast::Expr, outer: bool| self.depends_on_call_focus(e, outer);
        let bindings = |bindings: &[ast::Binding]| bindings.iter().any(|b| at(&b.sequence, outer));
        match expr {
            ast::Expr::FunctionCall { name, args } => {
                let builtin = functions::resolve(name, args.len(), self.context.xslt_functions())
                    .ok()
                    .flatten();
                let focus = matches!(builtin, Some(Builtin::Current))
                    || (outer && matches!(builtin, Some(Builtin::Position | Builtin::Last)));
                let host = builtin.is_none() && self.context.function(name, args.len()).is_some();
                focus || host || args.iter().any(|a| at(a, outer))
            }
            ast::Expr::Literal(_) | ast::Expr::VarRef(_) | ast::Expr::ContextItem => false,
            ast::Expr::Sequence(items) => items.iter().any(|e| at(e, outer)),
            ast::Expr::Filter { base, predicates } => {
                at(base, outer) || predicates.iter().any(|p| at(p, false))
            }
            ast::Expr::Path(path) => path.steps.iter().enumerate().any(|(i, step)| match step {
                ast::Step::Axis(axis_step) => axis_step.predicates.iter().any(|p| at(p, false)),
                ast::Step::Expr(e) => {
                    at(e, outer && i == 0 && path.start == ast::PathStart::Relative)
                }
            }),
            ast::Expr::Negate(e)
            | ast::Expr::Castable { operand: e, .. }
            | ast::Expr::Cast { operand: e, .. }
            | ast::Expr::InstanceOf { operand: e, .. } => at(e, outer),
            ast::Expr::Union(lhs, rhs)
            | ast::Expr::Range(lhs, rhs)
            | ast::Expr::And(lhs, rhs)
            | ast::Expr::Or(lhs, rhs)
            | ast::Expr::Arithmetic { lhs, rhs, .. }
            | ast::Expr::Comparison { lhs, rhs, .. } => at(lhs, outer) || at(rhs, outer),
            ast::Expr::If {
                condition,
                then,
                otherwise,
            } => at(condition, outer) || at(then, outer) || at(otherwise, outer),
            ast::Expr::For { bindings: b, body } => bindings(b) || at(body, outer),
            ast::Expr::Quantified {
                bindings: b,
                satisfies,
                ..
            } => bindings(b) || at(satisfies, outer),
        }
    }

    /// Whether the predicates of a `child::` step can be moved to a `descendant::` step
    /// (`//name[p]`): none of them may depend on the position.
    fn positional(predicates: &[Predicate]) -> bool {
        predicates
            .iter()
            .any(|p| p.kind != PredicateKind::Boolean || calls_focus(&p.expr, true))
    }

    fn path(&mut self, path: &ast::PathExpr) -> Result<(Expr, Props)> {
        let steps = self.path_steps(path)?;
        let mut acc = path_root(path.start);
        for (index, (step, compiled)) in steps.into_iter().enumerate() {
            // A step is evaluated once per item of the steps before it: a loop, but for
            // the first step of a relative path.
            let in_loop = path.start == ast::PathStart::Root || index > 0;
            let focus = acc.as_ref().map_or(self.focus, |(_, p)| p.ty);
            let rhs = self.path_step(step, compiled, focus, in_loop)?;
            acc = Some(join(acc, rhs));
        }
        acc.ok_or_else(|| Error::new(ErrorCode::Internal, "empty path"))
    }

    /// The steps of a path, as they are compiled: `descendant-or-self::node()/child::name`
    /// without positional predicate is `descendant::name`, which keeps document order
    /// from a single node. The predicates are compiled once, whichever step they end up
    /// in (a reference to a host variable is reported once).
    fn path_steps<'p>(
        &mut self,
        path: &'p ast::PathExpr,
    ) -> Result<Vec<(PathStep<'p>, Option<Vec<Predicate>>)>> {
        let mut steps = Vec::with_capacity(path.steps.len());
        let mut i = 0;
        while i < path.steps.len() {
            let step = &path.steps[i];
            if let (ast::Step::Axis(dos), Some(ast::Step::Axis(child))) =
                (step, path.steps.get(i + 1))
                && dos.axis == ast::Axis::DescendantOrSelf
                && dos.test == ast::NodeTest::Kind(KindTest::AnyKind)
                && dos.predicates.is_empty()
                && child.axis == ast::Axis::Child
            {
                let test = node_test(&child.test, NodeAxis::Child);
                let focus = Typing::of(StaticType::of_test(&test));
                let predicates = self.step_predicates(focus, &child.predicates)?;
                if !Self::positional(&predicates) {
                    steps.push((PathStep::Descendant(child), Some(predicates)));
                    i += 2;
                    continue;
                }
                steps.push((PathStep::Ast(step), None));
                steps.push((PathStep::Ast(&path.steps[i + 1]), Some(predicates)));
                i += 2;
                continue;
            }
            steps.push((PathStep::Ast(step), None));
            i += 1;
        }
        Ok(steps)
    }

    /// One step of a path, whose context items have static type `focus`.
    fn path_step(
        &mut self,
        step: PathStep<'_>,
        compiled: Option<Vec<Predicate>>,
        focus: Typing,
        in_loop: bool,
    ) -> Result<(Expr, Props)> {
        match step {
            PathStep::Ast(ast::Step::Axis(axis_step)) => {
                self.axis_step(node_axis(axis_step.axis), axis_step, compiled)
            }
            PathStep::Descendant(axis_step) => {
                self.axis_step(NodeAxis::Descendant, axis_step, compiled)
            }
            PathStep::Ast(ast::Step::Expr(e)) => {
                let outer = std::mem::replace(&mut self.focus, focus);
                if in_loop {
                    self.repeated += 1;
                }
                let compiled = self.expr(e);
                if in_loop {
                    self.repeated -= 1;
                }
                self.focus = outer;
                compiled
            }
        }
    }

    /// An axis step; its predicates compiled here unless `compiled` already holds them
    /// (compiled with the same focus).
    fn axis_step(
        &mut self,
        axis: NodeAxis,
        step: &ast::AxisStep,
        compiled: Option<Vec<Predicate>>,
    ) -> Result<(Expr, Props)> {
        let test = node_test(&step.test, axis);
        let ty = StaticType::of_test(&test);
        let predicates = match compiled {
            Some(predicates) => predicates,
            None => self.step_predicates(Typing::of(ty), &step.predicates)?,
        };
        Ok(axis_step_of(axis, test, ty, predicates))
    }

    fn slash(lhs: Expr, lp: Props, rhs: Expr, rp: Props) -> (Expr, Props) {
        let axis = step_axis(&rhs);
        let rhs_kinds = if axis.is_some() {
            Kinds::Nodes
        } else {
            rp.kinds
        };
        let (mode, props) = match rhs_kinds {
            Kinds::Atomics => (
                PathMode::Atomic,
                Props::atomic(lp.max_one && rp.max_one, rp.class).typing(rp.ty),
            ),
            Kinds::Unknown => (
                PathMode::Dynamic,
                Props::unknown(lp.max_one && rp.max_one).typing(rp.ty),
            ),
            Kinds::Nodes => {
                let ordered = axis.is_some_and(|a| path_is_ordered(lp, a));
                let peer = if lp.max_one {
                    rp.peer
                } else {
                    lp.peer
                        && rp.peer
                        && matches!(
                            axis,
                            Some(NodeAxis::Child | NodeAxis::Attribute | NodeAxis::SelfAxis)
                        )
                };
                (
                    if ordered {
                        PathMode::Ordered
                    } else {
                        PathMode::Sort
                    },
                    Props::nodes(lp.max_one && rp.max_one, true, peer).typing(rp.ty),
                )
            }
        };
        let rhs_uses_last = calls_focus(&rhs, false);
        (
            Expr::Path {
                lhs: boxed(lhs),
                rhs: boxed(rhs),
                mode,
                rhs_uses_last,
            },
            props,
        )
    }

    fn call(&mut self, name: &QName, args: &[ast::Expr]) -> Result<(Expr, Props)> {
        let builtin = functions::resolve(name, args.len(), self.context.xslt_functions())?;
        let Some(builtin) = builtin else {
            return match self.context.function(name, args.len()) {
                Some(id) => self.host_call(id, args),
                None => err(
                    ErrorCode::Xpst0017,
                    format!(
                        "Cannot find a {}-argument function named {}{}",
                        args.len(),
                        name.namespace
                            .as_deref()
                            .map(|ns| format!("Q{{{ns}}}"))
                            .unwrap_or_default(),
                        name.local
                    ),
                ),
            };
        };
        let data = self.call_data(builtin, args)?;
        // The timezone is in `data`: durations are not values here.
        let args = match data {
            CallData::Timezone(_) => &args[..1],
            _ => args,
        };
        let mut compiled = Vec::with_capacity(args.len());
        let mut arg_props = Vec::with_capacity(args.len());
        for arg in args {
            let (e, p) = self.expr(arg)?;
            compiled.push(e);
            arg_props.push(p);
        }
        Ok(builtin_call(builtin, data, compiled, &arg_props))
    }
    /// A call to a host function.
    fn host_call(&mut self, id: FunctionId, args: &[ast::Expr]) -> Result<(Expr, Props)> {
        let mut compiled = Vec::with_capacity(args.len());
        for arg in args {
            let (expr, _) = self.expr(arg)?;
            compiled.push(HostArg {
                lazy: !self.argument_is_eager(arg),
                expr: Arc::new(expr),
            });
        }
        // Of its declared type once type-checked (`UserFunctionCall`), of unknown type
        // before.
        let ty = self.context.function_type(id).ty.unparsed();
        Ok((
            Expr::HostCall { id, args: compiled },
            Props::unknown(false).typing(ty),
        ))
    }

    fn call_data(&self, builtin: Builtin, args: &[ast::Expr]) -> Result<CallData> {
        let literal = |i: usize| match args.get(i) {
            Some(ast::Expr::Literal(ast::Literal::String(s))) => Some(s.as_str()),
            _ => None,
        };
        match builtin {
            Builtin::Matches | Builtin::Replace | Builtin::Tokenize => {
                let flags_at = if builtin == Builtin::Replace { 3 } else { 2 };
                let flags = if args.len() > flags_at {
                    literal(flags_at)
                } else {
                    Some("")
                };
                Ok(match (literal(1), flags) {
                    (Some(pattern), Some(flags)) => CallData::Regex(Arc::new(
                        XPathRegex::new(pattern, flags).map_err(Error::from),
                    )),
                    _ => CallData::None,
                })
            }
            Builtin::SystemProperty => {
                let Some(text) = literal(0) else {
                    return err(
                        ErrorCode::Unsupported,
                        "system-property() with an argument that is not a string literal",
                    );
                };
                self.property_name(text.trim()).map(CallData::Property)
            }
            Builtin::ElementAvailable | Builtin::FunctionAvailable => {
                self.availability(builtin, args).map(CallData::Available)
            }
            Builtin::Document => Ok(CallData::Base(self.context.static_base_uri())),
            Builtin::AdjustDate | Builtin::AdjustDateTime => {
                timezone_argument(&args[1]).map(CallData::Timezone)
            }
            _ => Ok(CallData::None),
        }
    }

    /// The answer of `element-available` or `function-available`, from its literal
    /// arguments: the element's from the static context, the function's from the
    /// stylesheet functions, then the library ([`functions::builtin_available`]).
    fn availability(&self, builtin: Builtin, args: &[ast::Expr]) -> Result<bool> {
        let literal = |i: usize| match args.get(i) {
            Some(ast::Expr::Literal(ast::Literal::String(s))) => Some(s.as_str()),
            _ => None,
        };
        let f = builtin.name();
        let Some(text) = literal(0) else {
            return err(
                ErrorCode::Unsupported,
                format!("{f}() with an argument that is not a string literal"),
            );
        };
        let mut name = self.property_name(text.trim())?;
        let unknown = || {
            Error::new(
                ErrorCode::Unsupported,
                format!("{f}({text:?}): Saxon-HE's answer is not known here"),
            )
        };
        if builtin == Builtin::ElementAvailable {
            if name.namespace.is_none() {
                return err(
                    ErrorCode::Unsupported,
                    format!("element-available() of the unprefixed name {text:?}"),
                );
            }
            return self.context.element_available(&name).ok_or_else(unknown);
        }
        let arity = match args.get(1) {
            None => None,
            Some(ast::Expr::Literal(ast::Literal::Integer(n))) => {
                Some(n.parse::<usize>().map_err(|_| {
                    Error::new(
                        ErrorCode::Unsupported,
                        format!("function-available() with the arity {n}"),
                    )
                })?)
            }
            Some(_) => {
                return err(
                    ErrorCode::Unsupported,
                    "function-available() with an arity that is not an integer literal",
                );
            }
        };
        if name.prefix.is_none() && name.namespace.is_none() {
            // An unprefixed name is in the default function namespace.
            name.namespace = Some(einvoice_xpath::FN_NAMESPACE.to_owned());
        }
        let stylesheet = match arity {
            Some(a) => self.context.function(&name, a).is_some(),
            None => (0..=64).any(|a| self.context.function(&name, a).is_some()),
        };
        if stylesheet {
            return Ok(true);
        }
        functions::builtin_available(&name, arity).ok_or_else(unknown)
    }

    fn property_name(&self, text: &str) -> Result<QName> {
        let invalid = || {
            Error::new(
                ErrorCode::Xtde1390,
                format!("Invalid QName {text:?} in system-property()"),
            )
        };
        // `Q{uri}local`, an EQName (the parser writes a lexical QName so).
        if let Some(rest) = text.strip_prefix("Q{") {
            return match rest.split_once('}') {
                Some((uri, local)) if !uri.contains('{') && einvoice_xpath::is_ncname(local) => {
                    Ok(QName {
                        prefix: None,
                        namespace: (!uri.is_empty()).then(|| uri.to_owned()),
                        local: local.to_owned(),
                    })
                }
                _ => Err(invalid()),
            };
        }
        match text.split_once(':') {
            None if einvoice_xpath::is_ncname(text) => Ok(QName::local(text)),
            Some((prefix, local))
                if einvoice_xpath::is_ncname(prefix) && einvoice_xpath::is_ncname(local) =>
            {
                let namespace = self.context.namespace_uri(prefix).ok_or_else(invalid)?;
                Ok(QName {
                    prefix: Some(prefix.to_owned()),
                    namespace: Some(namespace),
                    local: local.to_owned(),
                })
            }
            _ => Err(invalid()),
        }
    }
}

/// A reference to a variable of the host: of the type the host gives, and the literal it
/// gives when Saxon replaces the reference by one.
fn reference(info: &VariableInfo) -> (Expr, Props) {
    let value_type = &info.value_type;
    if let Some(values) = &value_type.constant {
        let expr = match &**values {
            [one] => Expr::Literal(one.clone()),
            many => Expr::Sequence(many.iter().cloned().map(Expr::Literal).collect()),
        };
        let props = Props::atomic(values.len() <= 1, Class::Unknown)
            .typing(value_type.ty)
            .exactly_one(values.len() == 1)
            .folded(value_type.folding);
        return (expr, props);
    }
    (
        Expr::External(info.id),
        Props::unknown(info.cardinality == Cardinality::AtMostOne).typing(value_type.ty),
    )
}

fn literal_value(literal: &ast::Literal) -> Result<(Expr, Props)> {
    let (value, class) = match literal {
        ast::Literal::String(s) => (AtomicValue::String(s.clone()), Class::NotNumeric),
        ast::Literal::Integer(text) => {
            (AtomicValue::Integer(Integer::parse(text)?), Class::Unknown)
        }
        ast::Literal::Decimal(text) => {
            (AtomicValue::Decimal(Decimal::parse(text)?), Class::Unknown)
        }
        ast::Literal::Double(text) => (AtomicValue::Double(parse_double(text)?), Class::Unknown),
    };
    let ty = StaticType::of_atomic(value.atomic_type());
    Ok((
        Expr::Literal(value),
        Props::atomic(true, class)
            .typed(ty)
            .exactly_one(true)
            .folded(Folding::Parsed),
    ))
}

/// The static type of a call to a built-in function, when it does not follow from what
/// the function returns: `first` is the type of the first argument and whether it is
/// exactly one item.
fn call_type(builtin: Builtin, first: Option<(StaticType, bool)>) -> Option<StaticType> {
    let arg = first.map_or(StaticType::Unknown, |(t, _)| t);
    Some(match builtin {
        Builtin::Count
        | Builtin::StringLength
        | Builtin::Position
        | Builtin::Last
        | Builtin::StringToCodepoints
        | Builtin::XsInteger => StaticType::Integer,
        Builtin::Number => StaticType::Double,
        Builtin::XsDecimal => StaticType::Decimal,
        // `Sum.getResultItemType`.
        Builtin::Sum => {
            let base = arg.numeric();
            if first.is_some_and(|(_, one)| one) {
                base
            } else {
                base.union(StaticType::Integer)
            }
        }
        // AS_PRIM_ARG0: the atomized type of the argument, untyped as double.
        Builtin::Round | Builtin::Abs | Builtin::Floor | Builtin::Ceiling => arg.negated(),
        // AS_ARG0.
        Builtin::Reverse => arg,
        Builtin::DistinctValues | Builtin::Current => StaticType::Unknown,
        Builtin::Document => StaticType::UntypedNodes,
        _ => return None,
    })
}

/// Whether a predicate depends on more than the focus (`current()`, the current date
/// and time, `document()`), so that Saxon does not fold the filter.
fn depends_on_more_than_focus(expr: &Expr) -> bool {
    let any = |items: &[Expr]| items.iter().any(depends_on_more_than_focus);
    let preds = |predicates: &[Predicate]| {
        predicates
            .iter()
            .any(|p| depends_on_more_than_focus(&p.expr))
    };
    match expr {
        Expr::Call { function, args, .. } => {
            matches!(
                function,
                Builtin::Current | Builtin::CurrentDateTime | Builtin::Document
            ) || any(args)
        }
        Expr::Literal(_) | Expr::ContextItem | Expr::Root | Expr::Local(_) | Expr::External(_) => {
            false
        }
        Expr::HostCall { args, .. } => args.iter().any(|a| depends_on_more_than_focus(&a.expr)),
        Expr::Sequence(args) => any(args),
        Expr::Filter { base, predicates } => depends_on_more_than_focus(base) || preds(predicates),
        Expr::Step(step) => preds(&step.predicates),
        Expr::Path { lhs, rhs, .. }
        | Expr::Union { lhs, rhs, .. }
        | Expr::Arithmetic { lhs, rhs, .. }
        | Expr::Range(lhs, rhs)
        | Expr::GeneralComparison { lhs, rhs, .. }
        | Expr::ValueComparison { lhs, rhs, .. }
        | Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::For {
            sequence: lhs,
            body: rhs,
        }
        | Expr::Quantified {
            sequence: lhs,
            satisfies: rhs,
            ..
        } => depends_on_more_than_focus(lhs) || depends_on_more_than_focus(rhs),
        Expr::Negate(e)
        | Expr::InstanceOf { operand: e, .. }
        | Expr::Castable { operand: e, .. }
        | Expr::Cast { operand: e, .. } => depends_on_more_than_focus(e),
        Expr::If {
            condition,
            then,
            otherwise,
        } => {
            depends_on_more_than_focus(condition)
                || depends_on_more_than_focus(then)
                || depends_on_more_than_focus(otherwise)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::SimpleStaticContext;
    use einvoice_xpath::{NamespaceMap, XS_NAMESPACE, parse_expr};

    /// The static types of an expression, and whether it is an up-casting `xs:decimal`.
    fn typing(text: &str) -> (Typing, bool) {
        let ns = NamespaceMap::new().bind("xs", XS_NAMESPACE);
        let context = SimpleStaticContext::new();
        let mut compiler = Compiler {
            context: &context,
            locals: Vec::new(),
            focus: Typing::of(StaticType::Unknown),
            repeated: 0,
        };
        let (expr, props) = compiler.expr(&parse_expr(text, &ns).unwrap()).unwrap();
        let upcast = matches!(
            expr,
            Expr::Call {
                function: Builtin::XsDecimal,
                data: CallData::Upcast,
                ..
            }
        );
        (props.ty, upcast)
    }

    #[test]
    fn calculator_result_types() {
        use StaticType::{Decimal, Double, Integer, Unknown, UntypedAtomic};
        let t = StaticType::arithmetic;
        assert_eq!(t(ops::ArithmeticOp::Add, Integer, Integer), Integer);
        assert_eq!(t(ops::ArithmeticOp::Divide, Integer, Integer), Decimal);
        assert_eq!(
            t(ops::ArithmeticOp::IntegerDivide, Decimal, Integer),
            Integer
        );
        assert_eq!(
            t(ops::ArithmeticOp::IntegerDivide, UntypedAtomic, Integer),
            Integer
        );
        assert_eq!(
            t(ops::ArithmeticOp::Multiply, UntypedAtomic, Integer),
            Double
        );
        assert_eq!(t(ops::ArithmeticOp::Subtract, Decimal, Integer), Decimal);
        assert_eq!(t(ops::ArithmeticOp::Add, Unknown, Integer), Unknown);
        assert_eq!(Integer.union(Decimal), Decimal);
        assert_eq!(Integer.union(Double), Unknown);
        assert_eq!(StaticType::Empty.union(Integer), Integer);
    }

    #[test]
    fn xs_decimal_upcasts_static_integers_only() {
        // Statically xs:integer: up-cast.
        assert!(typing("xs:decimal(300)").1);
        assert!(typing("xs:decimal(count(//a) * 100)").1);
        assert!(
            typing("xs:decimal(3000 div 10)").1,
            "literal arithmetic is folded"
        );
        assert!(
            typing("xs:decimal((300, 'a')[1])").1,
            "folded when optimized"
        );
        // Statically decimal, unknown or untyped: the converter of the run time.
        assert!(!typing("xs:decimal(count(//a) * 1000 div 10)").1);
        assert!(!typing("xs:decimal((300, 2.5)[1])").1);
        assert!(!typing("xs:decimal(if (true()) then 300 else 'a')").1);
        assert!(!typing("xs:decimal(sum((150, 150)) div 1)").1);
        assert!(!typing("xs:decimal(//a)").1);
        assert!(!typing("xs:decimal(('a', 300)[2])").1);
        assert_eq!(typing("(300, 'a')[1]").0.checked, StaticType::Unknown);
        assert_eq!(typing("(300, 'a')[1]").0.optimized, StaticType::Integer);
    }

    #[test]
    fn types_before_type_checking() {
        use StaticType::{Decimal, Integer, Unknown};
        let parsed = |text: &str| typing(text).0.parsed;
        // Arithmetic has no calculator before type checking; unary minus of a literal is
        // folded by the parser.
        assert_eq!(parsed("count(//a) * 100"), Unknown);
        assert_eq!(typing("count(//a) * 100").0.checked, Integer);
        assert_eq!(parsed("-count(//a)"), Unknown);
        assert_eq!(parsed("-1"), Integer);
        assert_eq!(parsed("count(//a)"), Integer);
        assert_eq!(parsed("if (true()) then 300 else 1.5"), Decimal);
        assert_eq!(parsed("for $i in (1, 2) return $i"), Unknown);
        // `E[. instance of T]` is of type T before type checking, whatever E.
        let filter = "(count(//a) * 100)[. instance of xs:decimal]";
        assert_eq!(parsed(filter), Decimal);
        assert_eq!(typing(filter).0.checked, Integer);
    }

    #[test]
    fn decimal_casts_and_divisions() {
        let ns = NamespaceMap::new().bind("xs", XS_NAMESPACE);
        let context = SimpleStaticContext::new();
        let compiled = |text: &str| {
            let mut compiler = Compiler {
                context: &context,
                locals: Vec::new(),
                focus: Typing::of(StaticType::Unknown),
                repeated: 0,
            };
            compiler.expr(&parse_expr(text, &ns).unwrap()).unwrap()
        };
        let removed = |text: &str| {
            matches!(
                compiled(text).0,
                Expr::Call {
                    data: CallData::Unchanged,
                    ..
                }
            )
        };
        assert!(removed("xs:decimal(count(//a) div 1)"));
        assert!(removed("xs:decimal((300, 2.5)[1])"));
        assert!(!removed("xs:decimal(count(//a))"));
        assert!(!removed("xs:decimal(//a)"));
        // A removed cast has the type of its argument once it is gone.
        let (_, props) = compiled("xs:decimal((300, 2.5)[1])");
        assert_eq!(props.ty.checked, StaticType::Decimal);
        assert_eq!(props.ty.optimized, StaticType::Integer);
        let calculator = |text: &str| match compiled(text).0 {
            Expr::Arithmetic { calculator, .. } => calculator,
            other => panic!("not arithmetic: {other:?}"),
        };
        assert_eq!(
            calculator("count(//a) div 1 div 3"),
            Calculator::DecimalDivide
        );
        assert_eq!(
            calculator("3 div (count(//a) div 1)"),
            Calculator::DecimalDivide
        );
        assert_eq!(calculator("count(//a) div 3"), Calculator::Dynamic);
        assert_eq!(calculator("count(//a) div 1 * 3"), Calculator::Dynamic);
        assert_eq!(calculator("(-1, 1.5)[1] div 300"), Calculator::Dynamic);
        assert_eq!(calculator("//a div 1.5"), Calculator::Dynamic);
    }
}
