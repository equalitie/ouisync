mod parse;

use std::{collections::HashSet, fmt, path::Path, slice, str::FromStr};

use anyhow::{Error, Result, format_err};
use heck::ToPascalCase;

/// Items extracted from the rust codebase used as the source for codegen.
#[derive(Default, Debug)]
pub struct Context {
    pub request: Request,
    pub response: Response,
    pub items: Vec<(String, Item)>,
}

impl Context {
    pub fn parse(sources: &[impl AsRef<Path>]) -> Result<Self> {
        let mut ctx = Self::default();

        for source in sources {
            let source = source.as_ref();
            parse::parse_file(&mut ctx, source, true)?;
        }

        ctx.request.sort();
        ctx.response = Response::from(&ctx.request);

        Ok(ctx)
    }
}

#[derive(Default, Eq, PartialEq, Debug)]
pub struct Request {
    pub variants: Vec<(String, RequestVariant)>,
}

impl Request {
    fn sort(&mut self) {
        self.variants.sort_by(|(a, _), (b, _)| a.cmp(b));
    }

    pub fn to_enum(&self) -> ComplexEnum {
        let variants = self
            .variants
            .iter()
            .map(|(name, variant)| {
                (
                    name.to_pascal_case(),
                    ComplexVariant {
                        docs: Docs::default(),
                        fields: variant.fields.clone(),
                        is_stream_request: variant.ret_stream_item.is_some(),
                    },
                )
            })
            .collect();

        ComplexEnum {
            visibility: Visibility::Private,
            docs: Docs::default(),
            variants,
        }
    }
}

#[derive(Eq, PartialEq, Debug, Clone)]
pub struct RequestVariant {
    pub docs: Docs,
    pub fields: Fields,

    /// The return type of the handler for this variant
    pub ret: Type,

    /// If the handler returns a stream, the `Item` type of that stream. Otherwise `None`.
    ///
    /// Note: this can't be automatically inferred from the handler's return type because the parser
    /// operates on raw tokens and doesn't have access to type information.
    pub ret_stream_item: Option<Type>,

    /// Whether the handler for this variant is async
    pub is_async: bool,

    /// Skip generating response variant and handler for this variant.
    pub skip: bool,
}

#[derive(Default, Debug)]
pub struct Response {
    pub variants: Vec<(String, Type)>,
}

impl Response {
    pub fn to_enum(&self) -> ComplexEnum {
        let variants = self
            .variants
            .iter()
            .map(|(name, ty)| {
                (
                    name.to_pascal_case(),
                    ComplexVariant {
                        docs: Docs::default(),
                        fields: match ty {
                            Type::Unit => Fields::Unit,
                            _ => Fields::Unnamed(Field {
                                docs: Docs::default(),
                                ty: ty.clone(),
                            }),
                        },
                        is_stream_request: false,
                    },
                )
            })
            .collect();

        ComplexEnum {
            visibility: Visibility::Private,
            docs: Docs::default(),
            variants,
        }
    }
}

impl<'a> From<&'a Request> for Response {
    fn from(request: &'a Request) -> Self {
        let types: HashSet<_> = request
            .variants
            .iter()
            .filter(|(_, variant)| !variant.skip)
            .map(|(_, variant)| {
                variant
                    .ret_stream_item
                    .as_ref()
                    .unwrap_or(&variant.ret)
                    .unwrap()
            })
            .collect();

        let mut variants: Vec<_> = types
            .into_iter()
            .map(|ty| {
                let name = ty.to_response_variant_name();
                (name, ty)
            })
            .collect();
        variants.push(("None".to_owned(), Type::Unit));
        variants.sort_by(|(a, _), (b, _)| a.cmp(b));

        Response { variants }
    }
}

pub trait ToResponseVariantName {
    fn to_response_variant_name(&self) -> String;
}

impl ToResponseVariantName for Type {
    fn to_response_variant_name(&self) -> String {
        match self {
            Type::Unit => "Unit".to_owned(),
            Type::Scalar(s) => s.to_response_variant_name(),
            Type::Vec(s) => pluralize(&s.to_response_variant_name()),
            Type::Map(_, v) => pluralize(&v.to_response_variant_name()),
            Type::Bytes => "Bytes".to_owned(),
            Type::Option(s) => s.to_response_variant_name(),
            Type::Result(t, _) => t.to_response_variant_name(),
        }
    }
}

impl ToResponseVariantName for str {
    fn to_response_variant_name(&self) -> String {
        let name = self.strip_suffix("Handle").unwrap_or(self);
        let name = if name == "PathBuf" { "Path" } else { name };
        name.to_pascal_case()
    }
}

fn pluralize(word: &str) -> String {
    if let Some(word) = word.strip_suffix('y') {
        format!("{word}ies")
    } else {
        format!("{word}s")
    }
}

#[derive(Debug)]
pub enum Item {
    SimpleEnum(SimpleEnum),
    ComplexEnum(ComplexEnum),
    Struct(Struct),
    Const(Const),
}

/// Simple enum (C-style enums)
#[derive(Debug)]
pub struct SimpleEnum {
    pub docs: Docs,
    pub repr: EnumRepr,
    pub variants: Vec<(String, SimpleVariant)>,
}

#[derive(Debug)]
pub struct SimpleVariant {
    pub docs: Docs,
    pub value: u64,
}

#[derive(Debug)]
pub enum EnumRepr {
    U8,
    U16,
    U32,
    U64,
}

impl FromStr for EnumRepr {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.trim();

        match input {
            "u8" => Ok(Self::U8),
            "u16" => Ok(Self::U16),
            "u32" => Ok(Self::U32),
            "u64" => Ok(Self::U64),
            _ => Err(format_err!("unsupported enum repr: {input}")),
        }
    }
}

/// Complex enum (discriminated union / algebraic data type / sum type)
#[derive(Debug)]
pub struct ComplexEnum {
    pub visibility: Visibility,
    pub docs: Docs,
    pub variants: Vec<(String, ComplexVariant)>,
}

#[derive(Debug)]
pub struct ComplexVariant {
    pub docs: Docs,
    pub fields: Fields,
    // Whether this variant was created from a `RequestVariant` whose `ret_stream_item` is `Some`.
    pub is_stream_request: bool,
}

#[derive(Debug)]
pub struct Struct {
    pub docs: Docs,
    pub fields: Fields,
    /// Is the struct content secret (e.g., password, secret key, ...)?
    pub secret: bool,
}

#[derive(Debug)]
pub struct Const {
    pub docs: Docs,
    pub value: u64,
}

#[derive(Debug)]
pub struct Newtype {
    pub docs: Docs,
    pub ty: Type,
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Fields {
    Named(Vec<(String, Field)>),
    Unnamed(Field),
    Unit,
}

impl Fields {
    pub fn len(&self) -> usize {
        match self {
            Self::Unnamed(_) => 1,
            Self::Named(fields) => fields.len(),
            Self::Unit => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Unnamed(_) => false,
            Self::Named(fields) => fields.is_empty(),
            Self::Unit => true,
        }
    }

    pub fn iter(&self) -> FieldsIter<'_> {
        match self {
            Self::Named(fields) => FieldsIter::Named(fields.iter()),
            Self::Unnamed(field) => FieldsIter::Unnamed(Some(field)),
            Self::Unit => FieldsIter::Unnamed(None),
        }
    }

    pub fn default_named<'a>(&'a self, default_name: &'a str) -> DefaultNamedFieldsIter<'a> {
        match self {
            Self::Named(fields) => DefaultNamedFieldsIter::Named(fields.iter()),
            Self::Unnamed(field) => {
                DefaultNamedFieldsIter::DefaultNamed(Some((default_name, field)))
            }
            Self::Unit => DefaultNamedFieldsIter::DefaultNamed(None),
        }
    }
}

impl<'a> IntoIterator for &'a Fields {
    type IntoIter = FieldsIter<'a>;
    type Item = (Option<&'a str>, &'a Field);

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone)]
pub enum FieldsIter<'a> {
    Named(slice::Iter<'a, (String, Field)>),
    Unnamed(Option<&'a Field>),
}

impl<'a> Iterator for FieldsIter<'a> {
    type Item = (Option<&'a str>, &'a Field);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Named(i) => i.next().map(|(name, field)| (Some(name.as_str()), field)),
            Self::Unnamed(i) => i.take().map(|field| (None, field)),
        }
    }
}

#[derive(Clone)]
pub enum DefaultNamedFieldsIter<'a> {
    Named(slice::Iter<'a, (String, Field)>),
    DefaultNamed(Option<(&'a str, &'a Field)>),
}

impl<'a> DefaultNamedFieldsIter<'a> {
    pub fn names(self) -> impl Iterator<Item = &'a str> + Clone {
        self.map(|(name, _field)| name)
    }
}

impl<'a> Iterator for DefaultNamedFieldsIter<'a> {
    type Item = (&'a str, &'a Field);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Named(i) => i.next().map(|(name, field)| (name.as_str(), field)),
            Self::DefaultNamed(i) => i.take(),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Field {
    pub docs: Docs,
    pub ty: Type,
}

#[derive(Default, Clone, Eq, PartialEq, Debug)]
pub struct Docs {
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum Type {
    Unit,
    Scalar(String),
    Option(String),
    Result(Box<Type>, String),
    Vec(String),
    Map(String, String),
    Bytes,
}

impl Type {
    pub fn serde_with(&self) -> Option<&str> {
        fn serde_with(name: &str) -> Option<&str> {
            match name {
                "PeerAddr" | "ShareToken" | "SocketAddr" => Some("helpers::str"),
                "Duration" => Some("helpers::millis"),
                _ => None,
            }
        }

        match self {
            Self::Scalar(name) => serde_with(name),
            Self::Vec(name) => match serde_with(name) {
                Some("helpers::str") => Some("helpers::strs"),
                Some(_) => unreachable!(),
                None => None,
            },
            _ => None,
        }
    }

    pub fn strip_suffix(&self, suffix: &str) -> Option<Self> {
        match self {
            Self::Scalar(s) => s.strip_suffix(suffix).map(|s| Self::Scalar(s.to_owned())),
            Self::Option(s) => s.strip_suffix(suffix).map(|s| Self::Option(s.to_owned())),
            Self::Result(ok, err) => ok
                .strip_suffix(suffix)
                .map(|ok| Self::Result(Box::new(ok), err.clone())),
            Self::Vec(s) => s.strip_suffix(suffix).map(|s| Self::Vec(s.to_owned())),
            Self::Map(k, v) => v
                .strip_suffix(suffix)
                .map(|v| Self::Map(k.clone(), v.to_owned())),
            Self::Unit | Self::Bytes => None,
        }
    }

    fn as_scalar(&self) -> Option<&str> {
        match self {
            Self::Scalar(name) => Some(name),
            _ => None,
        }
    }

    fn unwrap(&self) -> Self {
        match self {
            Self::Option(name) => Self::Scalar(name.clone()),
            Self::Result(ty, _) => ty.unwrap(),
            _ => self.clone(),
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unit => write!(f, "()"),
            Self::Scalar(ty) => write!(f, "{ty}"),
            Self::Option(ty) => write!(f, "Option<{ty}>"),
            Self::Result(ty, error) => write!(f, "Result<{ty}, {error}>"),
            Self::Vec(ty) => write!(f, "Vec<{ty}>"),
            Self::Map(k, v) => write!(f, "BTreeMap<{k}, {v}>"),
            Self::Bytes => write!(f, "Bytes"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Visibility {
    Public,
    Private,
}
