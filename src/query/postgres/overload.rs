use crate::query::{Analyzer, ExprType, QueryTypeError, type_mismatch};
use crate::schema::ColumnType;

use super::{catalog, types};

pub(super) struct Candidate<'a> {
    pub args: Vec<&'static str>,
    pub result: &'static str,
    pub expanded_variadic: bool,
    pub search_position: usize,
    pub registered_result: Option<&'a ColumnType>,
}

impl Candidate<'_> {
    fn exact_matches(&self, inputs: &[Option<&str>]) -> usize {
        self.args
            .iter()
            .zip(inputs)
            .filter(|(target, source)| Some(**target) == **source)
            .count()
    }

    fn matches(&self, inputs: &[Option<&str>]) -> bool {
        self.args
            .iter()
            .zip(inputs)
            .all(|(&target, &source)| accepts(source, target))
    }

    fn preferred_matches(&self, inputs: &[Option<&str>]) -> usize {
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
                match (catalog::pg_type(source), catalog::pg_type(target)) {
                    (Some(source), Some(target)) => {
                        source.category == target.category && target.preferred
                    }
                    _ => false,
                }
            })
            .count()
    }
}

fn accepts(source: Option<&str>, target: &str) -> bool {
    let Some(source) = source else {
        return true;
    };
    match target {
        "any" | "anyelement" | "anycompatible" => true,
        "anyarray" | "anycompatiblearray" => {
            catalog::pg_type(source).is_some_and(|ty| ty.element.is_some())
        }
        "anynonarray" | "anycompatiblenonarray" => {
            catalog::pg_type(source).is_some_and(|ty| ty.element.is_none())
        }
        "anyenum" => false,
        "anyrange" | "anycompatiblerange" => {
            catalog::range(source).is_some_and(|ty| ty.range == source)
        }
        "anymultirange" | "anycompatiblemultirange" => {
            catalog::range(source).is_some_and(|ty| ty.multirange == source)
        }
        _ => types::implicitly_casts(source, target),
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
struct PolyInputs {
    elements: Vec<Option<&'static str>>,
    array: Option<&'static str>,
    range: Option<&'static str>,
    multirange: Option<&'static str>,
    used: bool,
    nonarray: bool,
    enum_only: bool,
}

impl PolyInputs {
    fn push(&mut self, source: Option<&'static str>, shape: Shape, family: Family) -> Option<()> {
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
                catalog::pg_type(source)?.element?
            }
            Shape::Range | Shape::Multirange => {
                let range = catalog::range(source)?;
                set_consistent(&mut self.range, range.range)?;
                set_consistent(&mut self.multirange, range.multirange)?;
                range.subtype
            }
            Shape::Element | Shape::Nonarray | Shape::Enum => source,
        };
        self.elements.push(Some(element));
        Some(())
    }

    fn resolve(&self, family: Family) -> Option<PolyTypes> {
        if !self.used {
            return Some(PolyTypes::default());
        }
        let element = match family {
            Family::Exact => {
                let first = *self.elements.first()?.as_ref()?;
                self.elements
                    .iter()
                    .all(|ty| *ty == Some(first))
                    .then_some(first)?
            }
            Family::Compatible => {
                let common = types::common_id(&self.elements)?;
                self.elements
                    .iter()
                    .flatten()
                    .all(|ty| types::implicitly_casts(ty, common))
                    .then_some(common)?
            }
        };
        let scalar = catalog::pg_type(element)?;
        if self.enum_only || (self.nonarray && scalar.element.is_some()) {
            return None;
        }
        if let Some(range) = self.range.and_then(catalog::range)
            && element != range.subtype
        {
            return None;
        }
        Some(PolyTypes {
            element: Some(element),
            array: self.array.or(scalar.array),
            range: self.range,
            multirange: self.multirange,
        })
    }
}

fn set_consistent(slot: &mut Option<&'static str>, value: &'static str) -> Option<()> {
    (slot.get_or_insert(value) == &value).then_some(())
}

#[derive(Default)]
struct PolyTypes {
    element: Option<&'static str>,
    array: Option<&'static str>,
    range: Option<&'static str>,
    multirange: Option<&'static str>,
}

#[derive(Default)]
struct Resolution {
    exact: PolyTypes,
    compatible: PolyTypes,
}

impl Resolution {
    fn for_args(args: &[&str], inputs: &[Option<&'static str>]) -> Option<Self> {
        let mut exact = PolyInputs::default();
        let mut compatible = PolyInputs::default();
        for (&arg, &input) in args.iter().zip(inputs) {
            if let Some((family, shape)) = polymorphic(arg) {
                match family {
                    Family::Exact => exact.push(input, shape, family)?,
                    Family::Compatible => compatible.push(input, shape, family)?,
                }
            }
        }
        Some(Self {
            exact: exact.resolve(Family::Exact)?,
            compatible: compatible.resolve(Family::Compatible)?,
        })
    }

    fn concrete(&self, target: &'static str) -> Option<&'static str> {
        let Some((family, shape)) = polymorphic(target) else {
            return Some(target);
        };
        let types = match family {
            Family::Exact => &self.exact,
            Family::Compatible => &self.compatible,
        };
        match shape {
            Shape::Element | Shape::Nonarray | Shape::Enum => types.element,
            Shape::Array => types.array,
            Shape::Range => types.range,
            Shape::Multirange => types.multirange,
        }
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
    polymorphic: Resolution,
}

impl Resolved<'_> {
    pub fn result(&self) -> Result<ExprType, QueryTypeError> {
        let Self::Catalog(resolution) = self else {
            return Ok(ExprType::Known(ColumnType::Boolean));
        };
        if let Some(declared) = resolution.selected.registered_result {
            return Ok(ExprType::Known(declared.clone()));
        }
        let result = resolution
            .polymorphic
            .concrete(resolution.selected.result)
            .ok_or_else(|| {
                type_mismatch(format!(
                    "cannot determine result type {}",
                    resolution.selected.result
                ))
            })?;
        types::column(result).map(ExprType::Known)
    }

    pub fn argument(&self, position: usize) -> Result<Option<ColumnType>, QueryTypeError> {
        let resolution = match self {
            Self::Catalog(resolution) => resolution,
            Self::EnumComparison(argument) => return Ok(Some(argument.clone())),
        };
        let target = resolution.selected.args[position];
        if target == "any" {
            return Ok(None);
        }
        let target = resolution
            .polymorphic
            .concrete(target)
            .ok_or_else(|| type_mismatch(format!("cannot determine argument type {target}")))?;
        types::column(target).map(Some)
    }
}

pub(super) fn resolve<'a>(
    analyzer: &Analyzer<'_, super::Postgres<'_>>,
    name: &str,
    inputs: &[ExprType],
    candidates: Vec<Candidate<'a>>,
    kind: Overload,
) -> Result<Resolved<'a>, QueryTypeError> {
    let ids = inputs
        .iter()
        .map(types::expr_id)
        .collect::<Result<Vec<_>, _>>()?;
    let candidate = choose(candidates, &ids, name, kind)?;
    let polymorphic = Resolution::for_args(&candidate.args, &ids).ok_or_else(|| {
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
    inputs: &[Option<&'static str>],
    name: &str,
    kind: Overload,
) -> Result<Candidate<'a>, QueryTypeError> {
    let had_signature = !candidates.is_empty();
    let mut candidates = visible_candidates(candidates);
    let operator = matches!(kind, Overload::Operator);
    let binary_known = match inputs {
        [Some(known), None] | [None, Some(known)] if operator => Some([Some(*known); 2]),
        _ => None,
    };
    let exact_inputs: &[Option<&str>] = match &binary_known {
        Some(binary) => binary,
        None => inputs,
    };
    if let Some(candidate) = take_unique(&mut candidates, |candidate| {
        candidate.exact_matches(exact_inputs) == inputs.len()
    }) {
        return Ok(candidate);
    }
    candidates.retain(|candidate| candidate.matches(inputs));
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
            candidate.matches(&assumed) && Resolution::for_args(&candidate.args, &assumed).is_some()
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
    candidates.sort_by_key(|candidate| (candidate.search_position, candidate.expanded_variadic));
    let mut visible: Vec<Candidate<'_>> = Vec::new();
    for candidate in candidates {
        let obscured = visible.iter().any(|previous| {
            previous.args == candidate.args
                && (previous.search_position < candidate.search_position
                    || (!previous.expanded_variadic && candidate.expanded_variadic))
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

fn resolve_unknown_categories(candidates: &mut Vec<Candidate<'_>>, inputs: &[Option<&str>]) {
    let mut selected = Vec::new();
    for (index, _) in inputs
        .iter()
        .enumerate()
        .filter(|(_, source)| source.is_none())
    {
        let mut category = None;
        let mut conflict = false;
        for target in candidates
            .iter()
            .filter_map(|candidate| catalog::pg_type(candidate.args[index]))
        {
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
        let Some(category) = category.filter(|_| !conflict) else {
            return;
        };
        let preferred = candidates.iter().any(|candidate| {
            catalog::pg_type(candidate.args[index])
                .is_some_and(|ty| ty.category == category && ty.preferred)
        });
        selected.push((index, category, preferred));
    }
    let matches = |candidate: &Candidate<'_>| {
        selected.iter().all(|&(index, category, preferred)| {
            catalog::pg_type(candidate.args[index])
                .is_some_and(|ty| ty.category == category && (!preferred || ty.preferred))
        })
    };
    if candidates.iter().any(matches) {
        candidates.retain(matches);
    }
}

fn uniform_known_type(inputs: &[Option<&'static str>]) -> Option<&'static str> {
    let mut known = inputs.iter().flatten();
    let &first = known.next()?;
    (inputs.iter().any(Option::is_none) && known.all(|ty| *ty == first)).then_some(first)
}
