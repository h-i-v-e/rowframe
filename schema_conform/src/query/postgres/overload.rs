use std::borrow::Cow;

use crate::postgres::query_routines::RoutineSignature;
use crate::postgres::types::CustomTypes;
use crate::query::{Analyzer, ExprType, QueryTypeError, type_mismatch};
use crate::schema::ColumnType;

use super::{catalog, types};

pub(super) struct Candidate<'a> {
    pub args: Cow<'a, [TypeId<'a>]>,
    pub result: CandidateResult<'a>,
    pub variadic: Variadic,
    pub search_position: usize,
}

#[derive(PartialEq)]
pub(super) enum Variadic {
    None,
    Expanded,
    ExplicitAny,
    Misplaced,
}

impl Variadic {
    fn is_expanded(&self) -> bool {
        *self == Self::Expanded
    }
}

#[derive(Clone, Copy)]
pub(super) enum CandidateResult<'a> {
    Builtin {
        data_type: &'static str,
        columns: catalog::OutputColumns,
        kind: catalog::FunctionKind,
    },
    Registered(&'a ColumnType),
    Routine(&'a RoutineSignature),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum TypeId<'a> {
    Builtin(&'static str),
    Custom(&'a ColumnType),
}

impl<'a> TypeId<'a> {
    pub(super) fn declared(ty: &'a ColumnType) -> Self {
        types::id(ty).map_or(Self::Custom(ty), Self::Builtin)
    }

    fn builtin(self) -> Option<&'static str> {
        match self {
            Self::Builtin(name) => Some(name),
            Self::Custom(_) => None,
        }
    }

    fn catalog(self) -> Option<&'static catalog::PgType> {
        self.builtin().and_then(catalog::pg_type)
    }

    pub(super) fn variadic_element(self) -> Option<Self> {
        match self {
            Self::Builtin("any") => Some(self),
            Self::Builtin("anyarray") => Some(Self::Builtin("anyelement")),
            Self::Builtin("anycompatiblearray") => Some(Self::Builtin("anycompatible")),
            _ => self.element(),
        }
    }

    fn element(self) -> Option<Self> {
        match self {
            Self::Builtin(_) => self.catalog()?.element.map(Self::Builtin),
            Self::Custom(ColumnType::Array(element)) => Some(Self::declared(element)),
            Self::Custom(_) => None,
        }
    }

    fn is_enum(self, custom_types: &CustomTypes) -> bool {
        matches!(self, Self::Custom(ColumnType::PostgresSpecific(name)) if custom_types.is_enum(name))
    }

    fn column(self) -> Result<ColumnType, QueryTypeError> {
        match self {
            Self::Builtin(name) => types::column(name),
            Self::Custom(ty) => Ok(types::without_custom_modifiers(ty)),
        }
    }
}

impl PartialEq for TypeId<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Builtin(left), Self::Builtin(right)) => left == right,
            (Self::Custom(left), Self::Custom(right)) => types::same_type(left, right),
            _ => false,
        }
    }
}

impl Candidate<'_> {
    pub(super) fn operator(args: catalog::Inputs, result: &'static str) -> Self {
        Self {
            args: Cow::Borrowed(args),
            result: CandidateResult::Builtin {
                data_type: result,
                columns: &[],
                kind: catalog::FunctionKind::Regular,
            },
            variadic: Variadic::None,
            search_position: 0,
        }
    }

    pub(super) fn has_exact_args(&self, inputs: &[ExprType]) -> bool {
        self.args.iter().zip(inputs).all(|(&target, input)| {
            matches!(input, ExprType::Known(source) if TypeId::declared(source) == target)
        })
    }

    fn exact_matches(&self, inputs: &[Option<TypeId<'_>>]) -> usize {
        self.args
            .iter()
            .zip(inputs)
            .filter(|(target, source)| Some(**target) == **source)
            .count()
    }

    fn matches(&self, inputs: &[Option<TypeId<'_>>], custom_types: &CustomTypes) -> bool {
        self.args
            .iter()
            .zip(inputs)
            .all(|(&target, &source)| accepts(source, target, custom_types))
    }

    fn preferred_matches(&self, inputs: &[Option<TypeId<'_>>]) -> usize {
        self.args
            .iter()
            .zip(inputs)
            .filter(|&(target, source)| {
                let Some(source) = source else {
                    return false;
                };
                if source == target {
                    return true;
                }
                match (source.catalog(), target.catalog()) {
                    (Some(source), Some(target)) => {
                        source.category == target.category && target.preferred
                    }
                    _ => false,
                }
            })
            .count()
    }
}

fn accepts(source: Option<TypeId<'_>>, target: TypeId<'_>, custom_types: &CustomTypes) -> bool {
    let Some(source) = source else {
        return true;
    };
    let TypeId::Builtin(target) = target else {
        return source == target;
    };
    match target {
        "any" | "anyelement" | "anycompatible" => true,
        "anyarray" | "anycompatiblearray" => source.element().is_some(),
        "anynonarray" | "anycompatiblenonarray" => source.element().is_none(),
        "anyenum" => source.is_enum(custom_types),
        "anyrange" | "anycompatiblerange" => {
            matches!(source, TypeId::Builtin(source) if catalog::range(source).is_some_and(|ty| ty.range == source))
        }
        "anymultirange" | "anycompatiblemultirange" => {
            matches!(source, TypeId::Builtin(source) if catalog::range(source).is_some_and(|ty| ty.multirange == source))
        }
        _ => matches!(source, TypeId::Builtin(source) if types::implicitly_casts(source, target)),
    }
}

#[derive(Clone, Copy)]
enum Family {
    Exact,
    Compatible,
}

#[derive(Clone, Copy)]
enum Shape {
    Element,
    Nonarray,
    Array,
    Enum,
    Range,
    Multirange,
}

fn polymorphic(ty: &str) -> Option<(Family, Shape)> {
    use Family::{Compatible, Exact};
    use Shape::{Array, Element, Enum, Multirange, Nonarray, Range};
    Some(match ty {
        "anyelement" => (Exact, Element),
        "anynonarray" => (Exact, Nonarray),
        "anyarray" => (Exact, Array),
        "anyenum" => (Exact, Enum),
        "anyrange" => (Exact, Range),
        "anymultirange" => (Exact, Multirange),
        "anycompatible" => (Compatible, Element),
        "anycompatiblenonarray" => (Compatible, Nonarray),
        "anycompatiblearray" => (Compatible, Array),
        "anycompatiblerange" => (Compatible, Range),
        "anycompatiblemultirange" => (Compatible, Multirange),
        _ => return None,
    })
}

#[derive(Default)]
struct PolyInputs<'a> {
    elements: Vec<TypeId<'a>>,
    array: Option<TypeId<'a>>,
    range: Option<&'static str>,
    used: bool,
    nonarray: bool,
    enum_only: bool,
}

impl<'a> PolyInputs<'a> {
    fn push(&mut self, source: Option<TypeId<'a>>, shape: Shape, family: Family) -> Option<()> {
        self.used = true;
        self.nonarray |= matches!(shape, Shape::Nonarray);
        self.enum_only |= matches!(shape, Shape::Enum);
        let Some(source) = source else {
            return Some(());
        };
        let element = match shape {
            Shape::Array => {
                if matches!(family, Family::Exact) {
                    set_consistent(&mut self.array, source)?;
                }
                source.element()?
            }
            Shape::Range | Shape::Multirange => {
                let TypeId::Builtin(source) = source else {
                    return None;
                };
                let range = catalog::range(source)?;
                set_consistent(&mut self.range, range.range)?;
                TypeId::Builtin(range.subtype)
            }
            Shape::Element | Shape::Nonarray | Shape::Enum => source,
        };
        self.elements.push(element);
        Some(())
    }

    fn resolve(&self, family: Family, custom_types: &CustomTypes) -> Option<PolyTypes<'a>> {
        if !self.used {
            return Some(PolyTypes::default());
        }
        let element = match (family, self.elements.first()) {
            (Family::Exact, Some(&first))
            | (Family::Compatible, Some(&first @ TypeId::Custom(_))) => self
                .elements
                .iter()
                .all(|ty| *ty == first)
                .then_some(first)?,
            (Family::Compatible, _) => {
                let ids = self.elements.iter().copied().filter_map(TypeId::builtin);
                let common = types::common_id(ids)?;
                self.elements
                    .iter()
                    .all(|&ty| accepts(Some(ty), TypeId::Builtin(common), custom_types))
                    .then_some(TypeId::Builtin(common))?
            }
            _ => return None,
        };
        if (self.enum_only && !element.is_enum(custom_types))
            || (self.nonarray && element.element().is_some())
        {
            return None;
        }
        if let Some(range) = self.range.and_then(catalog::range)
            && element != TypeId::Builtin(range.subtype)
        {
            return None;
        }
        Some(PolyTypes {
            element: Some(element),
            array: self
                .array
                .or_else(|| element.catalog()?.array.map(TypeId::Builtin)),
            range: self.range,
        })
    }
}

fn set_consistent<T: PartialEq + Copy>(slot: &mut Option<T>, value: T) -> Option<()> {
    (slot.get_or_insert(value) == &value).then_some(())
}

#[derive(Default)]
struct PolyTypes<'a> {
    element: Option<TypeId<'a>>,
    array: Option<TypeId<'a>>,
    range: Option<&'static str>,
}

#[derive(Default)]
struct Resolution<'a> {
    exact: PolyTypes<'a>,
    compatible: PolyTypes<'a>,
}

impl<'a> Resolution<'a> {
    fn for_args(
        args: &[TypeId<'_>],
        inputs: &[Option<TypeId<'a>>],
        custom_types: &CustomTypes,
    ) -> Option<Self> {
        let mut exact = PolyInputs::default();
        let mut compatible = PolyInputs::default();
        for (&arg, &input) in args.iter().zip(inputs) {
            if let TypeId::Builtin(arg) = arg
                && let Some((family, shape)) = polymorphic(arg)
            {
                match family {
                    Family::Exact => exact.push(input, shape, family)?,
                    Family::Compatible => compatible.push(input, shape, family)?,
                }
            }
        }
        Some(Self {
            exact: exact.resolve(Family::Exact, custom_types)?,
            compatible: compatible.resolve(Family::Compatible, custom_types)?,
        })
    }

    fn column(&self, target: TypeId<'_>) -> Result<Option<ColumnType>, QueryTypeError> {
        let TypeId::Builtin(name) = target else {
            return target.column().map(Some);
        };
        let Some((family, shape)) = polymorphic(name) else {
            return target.column().map(Some);
        };
        let types = match family {
            Family::Exact => &self.exact,
            Family::Compatible => &self.compatible,
        };
        let concrete = match shape {
            Shape::Element | Shape::Nonarray | Shape::Enum => types.element,
            Shape::Array => types.array,
            Shape::Range => types.range.map(TypeId::Builtin),
            Shape::Multirange => types
                .range
                .and_then(catalog::range)
                .map(|range| TypeId::Builtin(range.multirange)),
        };
        if concrete.is_none()
            && matches!(shape, Shape::Array)
            && let Some(element @ TypeId::Custom(_)) = types.element
        {
            return Ok(Some(ColumnType::Array(Box::new(element.column()?))));
        }
        concrete.map(TypeId::column).transpose()
    }
}

pub(super) enum Overload {
    Function,
    Operator,
}

pub(super) enum Resolved<'a> {
    Catalog(CatalogResolution<'a>),
    EnumComparison(ColumnType),
}

pub(super) struct CatalogResolution<'a> {
    selected: Candidate<'a>,
    polymorphic: Resolution<'a>,
}

impl Resolved<'_> {
    pub fn result(&self) -> Result<ExprType, QueryTypeError> {
        let Self::Catalog(resolution) = self else {
            return Ok(ExprType::Known(ColumnType::Boolean));
        };
        resolution.result().map(ExprType::Known)
    }

    pub fn argument(&self, position: usize) -> Result<Option<ColumnType>, QueryTypeError> {
        let resolution = match self {
            Self::Catalog(resolution) => resolution,
            Self::EnumComparison(argument) => return Ok(Some(argument.clone())),
        };
        let target = resolution.selected.args[position];
        if target == TypeId::Builtin("any") {
            return Ok(None);
        }
        resolution
            .polymorphic
            .column(target)?
            .map(Some)
            .ok_or_else(|| type_mismatch(format!("cannot determine argument type {target:?}")))
    }
}

impl CatalogResolution<'_> {
    pub(super) fn declaration(&self) -> CandidateResult<'_> {
        self.selected.result
    }

    pub(super) fn result(&self) -> Result<ColumnType, QueryTypeError> {
        match self.declaration() {
            CandidateResult::Builtin { data_type, .. } => self.builtin_column(data_type),
            CandidateResult::Registered(declared) => Ok(declared.clone()),
            CandidateResult::Routine(signature) => {
                self.declared_column(&signature.result.data_type)
            }
        }
    }

    pub(super) fn builtin_column(
        &self,
        target: &'static str,
    ) -> Result<ColumnType, QueryTypeError> {
        self.polymorphic
            .column(TypeId::Builtin(target))?
            .ok_or_else(|| type_mismatch(format!("cannot determine result type {target}")))
    }

    pub(super) fn declared_column(
        &self,
        target: &ColumnType,
    ) -> Result<ColumnType, QueryTypeError> {
        match types::id(target).filter(|ty| polymorphic(ty).is_some()) {
            Some(name) => self.builtin_column(name),
            None => Ok(target.clone()),
        }
    }
}

pub(super) fn resolve<'a>(
    analyzer: &Analyzer<'_, super::Postgres<'_>>,
    name: &str,
    inputs: &'a [ExprType],
    candidates: Vec<Candidate<'a>>,
    kind: Overload,
) -> Result<Resolved<'a>, QueryTypeError> {
    let ids = inputs
        .iter()
        .map(|input| match (input, &kind) {
            (ExprType::Known(ty), Overload::Function) => Ok(Some(TypeId::declared(ty))),
            _ => types::expr_id(input).map(|ty| ty.map(TypeId::Builtin)),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let custom_types = analyzer.dialect.custom_types;
    let candidate = choose(candidates, &ids, name, kind, custom_types)?;
    match candidate.variadic {
        Variadic::Misplaced => {
            return Err(type_mismatch(
                "VARIADIC must mark the final declared argument",
            ));
        }
        Variadic::ExplicitAny
            if ids
                .last()
                .copied()
                .flatten()
                .and_then(TypeId::element)
                .is_none() =>
        {
            return Err(type_mismatch("VARIADIC argument must be an array"));
        }
        _ => {}
    }
    let polymorphic =
        Resolution::for_args(&candidate.args, &ids, custom_types).ok_or_else(|| {
            type_mismatch(format!(
                "cannot resolve polymorphic arguments to {name}: {inputs:?}"
            ))
        })?;
    let resolved = Resolved::Catalog(CatalogResolution {
        selected: candidate,
        polymorphic,
    });
    for (position, input) in inputs.iter().enumerate() {
        if matches!(input, ExprType::Parameter(_))
            && let Some(target) = resolved.argument(position)?
        {
            analyzer.constrain(input, &target)?;
        }
    }
    Ok(resolved)
}

fn choose<'a>(
    candidates: Vec<Candidate<'a>>,
    inputs: &[Option<TypeId<'_>>],
    name: &str,
    kind: Overload,
    custom_types: &CustomTypes,
) -> Result<Candidate<'a>, QueryTypeError> {
    let had_signature = !candidates.is_empty();
    let mut candidates = visible_candidates(candidates);
    let operator = matches!(kind, Overload::Operator);
    let binary_known = match inputs {
        [Some(known), None] | [None, Some(known)] if operator => Some([Some(*known); 2]),
        _ => None,
    };
    let exact_inputs = match &binary_known {
        Some(binary) => binary,
        None => inputs,
    };
    if let Some(candidate) = take_unique(&mut candidates, |candidate| {
        candidate.exact_matches(exact_inputs) == inputs.len()
    }) {
        return Ok(candidate);
    }
    candidates.retain(|candidate| candidate.matches(inputs, custom_types));
    if candidates.is_empty() {
        return Err(if operator || had_signature {
            type_mismatch(format!(
                "no PostgreSQL overload for {name} with arguments {inputs:?}"
            ))
        } else {
            QueryTypeError::UnknownFunction { name: name.into() }
        });
    }
    if candidates.len() > 1 {
        retain_best(&mut candidates, |candidate| candidate.exact_matches(inputs));
    }
    if candidates.len() > 1 {
        retain_best(&mut candidates, |candidate| {
            candidate.preferred_matches(inputs)
        });
    }
    if candidates.len() > 1 && inputs.iter().any(Option::is_none) {
        resolve_unknown_categories(&mut candidates, inputs);
    }
    if candidates.len() == 1 {
        return Ok(candidates.pop().expect("one candidate"));
    }
    if let Some(known) = uniform_known_type(inputs) {
        let assumed = vec![Some(known); inputs.len()];
        if let Some(candidate) = take_unique(&mut candidates, |candidate| {
            candidate.matches(&assumed, custom_types)
                && Resolution::for_args(&candidate.args, &assumed, custom_types).is_some()
        }) {
            return Ok(candidate);
        }
    }
    Err(if operator {
        type_mismatch(format!(
            "ambiguous PostgreSQL operator {name} for {inputs:?}"
        ))
    } else {
        QueryTypeError::AmbiguousFunction { name: name.into() }
    })
}

fn visible_candidates(mut candidates: Vec<Candidate<'_>>) -> Vec<Candidate<'_>> {
    candidates
        .sort_by_key(|candidate| (candidate.search_position, candidate.variadic.is_expanded()));
    let mut visible: Vec<Candidate<'_>> = Vec::new();
    for candidate in candidates {
        let obscured = visible.iter().any(|previous| {
            previous.args == candidate.args
                && (previous.search_position < candidate.search_position
                    || (!previous.variadic.is_expanded() && candidate.variadic.is_expanded()))
        });
        if !obscured {
            visible.push(candidate);
        }
    }
    visible
}

fn take_unique<'a>(
    candidates: &mut Vec<Candidate<'a>>,
    matches: impl Fn(&Candidate<'_>) -> bool,
) -> Option<Candidate<'a>> {
    let mut matching = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| matches(candidate));
    let (position, _) = matching.next()?;
    matching
        .next()
        .is_none()
        .then(|| candidates.swap_remove(position))
}

fn retain_best(candidates: &mut Vec<Candidate<'_>>, score: impl Fn(&Candidate<'_>) -> usize) {
    if let Some(best) = candidates.iter().map(&score).max() {
        candidates.retain(|candidate| score(candidate) == best);
    }
}

fn resolve_unknown_categories(candidates: &mut Vec<Candidate<'_>>, inputs: &[Option<TypeId<'_>>]) {
    let mut selected = Vec::new();
    for (index, _) in inputs
        .iter()
        .enumerate()
        .filter(|(_, source)| source.is_none())
    {
        let mut category = None;
        let mut conflict = false;
        let mut custom = false;
        for candidate in candidates.iter() {
            let Some(target) = candidate.args[index].catalog() else {
                custom = true;
                continue;
            };
            match category {
                None => category = Some(target.category),
                Some(previous) if previous != target.category => {
                    if target.category == b'S' {
                        category = Some(b'S');
                        conflict = false;
                    } else if previous != b'S' {
                        conflict = true;
                    }
                }
                _ => {}
            }
        }
        let Some(category) =
            category.filter(|category| !conflict && (!custom || *category == b'S'))
        else {
            return;
        };
        let preferred = candidates.iter().any(|candidate| {
            candidate.args[index]
                .catalog()
                .is_some_and(|ty| ty.category == category && ty.preferred)
        });
        selected.push((index, category, preferred));
    }
    let matches = |candidate: &Candidate<'_>| {
        selected.iter().all(|&(index, category, preferred)| {
            candidate.args[index]
                .catalog()
                .is_some_and(|ty| ty.category == category && (!preferred || ty.preferred))
        })
    };
    if candidates.iter().any(matches) {
        candidates.retain(matches);
    }
}

fn uniform_known_type<'a>(inputs: &[Option<TypeId<'a>>]) -> Option<TypeId<'a>> {
    let mut known = inputs.iter().flatten();
    let &first = known.next()?;
    (inputs.iter().any(Option::is_none) && known.all(|ty| *ty == first)).then_some(first)
}
