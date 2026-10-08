use anyhow::{Context as _, Error, Result, bail};
use heck::{AsLowerCamelCase, AsPascalCase, ToLowerCamelCase, ToSnakeCase};
use ouisync_api_parser::{
    ComplexEnum, Const, Context, Docs, Field, Fields, Item, RequestVariant, SimpleEnum, Struct,
    ToResponseVariantName, Type, Visibility,
};
use std::{borrow::Cow, fmt, io::Write};

pub(crate) fn generate(ctx: &Context, out: &mut dyn Write) -> Result<()> {
    writeln!(out, "{}", include_str!("support.dart"))?;

    for (name, item) in &ctx.items {
        match item {
            Item::SimpleEnum(item) => {
                write_simple_enum(out, name, item)?;

                if name == "ErrorCode" {
                    write_exception(out, item)?;
                }
            }
            Item::ComplexEnum(item) => write_complex_enum(out, name, item, true, true)?,
            Item::Struct(item) => write_struct(out, name, item)?,
            Item::Const(item) => write_const(out, name, item)?,
        }
    }

    write_complex_enum(out, "Request", &ctx.request.to_enum(), true, false)?;
    write_complex_enum(out, "Response", &ctx.response.to_enum(), false, true)?;

    write_api_class(out, "Session", false, &ctx.request.variants)?;
    write_api_class(out, "Repository", true, &ctx.request.variants)?;
    write_api_class(out, "File", true, &ctx.request.variants)?;
    write_api_class(out, "NetworkSocket", true, &ctx.request.variants)?;
    write_api_class(out, "NetworkStream", true, &ctx.request.variants)?;

    Ok(())
}

fn write_simple_enum(out: &mut dyn Write, name: &str, item: &SimpleEnum) -> Result<()> {
    write_docs(out, "", &item.docs)?;
    writeln!(out, "enum {name} {{")?;

    for (name, variant) in &item.variants {
        write_docs(out, I, &variant.docs)?;
        writeln!(out, "{I}{},", AsLowerCamelCase(name))?;
    }

    writeln!(out, "{I};")?;
    writeln!(out)?;

    // fromInt
    writeln!(out, "{I}static {name}? fromInt(int n) {{")?;
    writeln!(out, "{I}{I}switch (n) {{")?;

    for (variant_name, variant) in &item.variants {
        writeln!(
            out,
            "{I}{I}{I}case {}: return {}.{};",
            variant.value,
            name,
            AsLowerCamelCase(variant_name)
        )?;
    }

    writeln!(out, "{I}{I}{I}default: return null;")?;
    writeln!(out, "{I}{I}}}")?;

    writeln!(out, "{I}}}")?;
    writeln!(out)?;

    // toInt
    writeln!(out, "{I}int toInt() => switch (this) {{")?;

    for (variant_name, variant) in &item.variants {
        writeln!(
            out,
            "{I}{I}{I}{}.{} => {},",
            name,
            AsLowerCamelCase(variant_name),
            variant.value
        )?;
    }

    writeln!(out, "{I}{I}}};")?;
    writeln!(out)?;

    // decode
    writeln!(out, "{I}static {name}? decode(Unpacker u) {{")?;
    writeln!(out, "{I}{I}final n = u.unpackInt();")?;
    writeln!(out, "{I}{I}return n != null ? fromInt(n) : null;")?;
    writeln!(out, "{I}}}")?;
    writeln!(out)?;

    // encode
    writeln!(out, "{I}void encode(Packer p) {{")?;
    writeln!(out, "{I}{I}p.packInt(toInt());")?;
    writeln!(out, "{I}}}")?;
    writeln!(out)?;

    writeln!(out, "}}")?;
    writeln!(out)?;

    Ok(())
}

fn write_complex_enum(
    out: &mut dyn Write,
    name: &str,
    item: &ComplexEnum,
    encode: bool,
    decode: bool,
) -> Result<()> {
    write_visibility(out, item.visibility)?;
    write_docs(out, "", &item.docs)?;
    writeln!(out, "sealed class {name} {{")?;

    if encode {
        fn write_field_encode(out: &mut dyn Write, ty: &Type, name: &str) -> Result<()> {
            write!(out, "{I}{I}{I}{I}")?;
            DartType::try_from(ty)?.write_encode(out, name)?;
            writeln!(out, ";")?;
            Ok(())
        }

        writeln!(out, "{I}void encode(Packer p) {{")?;
        writeln!(out, "{I}{I}switch (this) {{")?;

        for (variant_name, variant) in &item.variants {
            writeln!(out, "{I}{I}{I}case {name}{variant_name}(")?;

            for (field_name, _) in &variant.fields {
                writeln!(
                    out,
                    "{I}{I}{I}{I}{0}: final {0},",
                    AsLowerCamelCase(field_name.unwrap_or(DEFAULT_FIELD_NAME))
                )?;
            }

            writeln!(out, "{I}{I}{I}):")?;

            match &variant.fields {
                Fields::Named(fields) => {
                    writeln!(out, "{I}{I}{I}{I}p.packMapLength(1);")?;
                    writeln!(out, "{I}{I}{I}{I}p.packString('{variant_name}');")?;
                    writeln!(out, "{I}{I}{I}{I}p.packListLength({});", fields.len())?;

                    for (field_name, field) in fields {
                        write_field_encode(out, &field.ty, &field_name.to_lower_camel_case())?;
                    }
                }
                Fields::Unnamed(field) => {
                    writeln!(out, "{I}{I}{I}{I}p.packMapLength(1);")?;
                    writeln!(out, "{I}{I}{I}{I}p.packString('{variant_name}');")?;
                    write_field_encode(out, &field.ty, DEFAULT_FIELD_NAME)?;
                }
                Fields::Unit => {
                    writeln!(out, "{I}{I}{I}{I}p.packString('{variant_name}');")?;
                }
            }
        }

        writeln!(out, "{I}{I}}}")?;
        writeln!(out, "{I}}}")?;
        writeln!(out)?;
    }

    if decode {
        writeln!(out, "{I}static {name}? decode(Unpacker u) {{")?;

        // Variants without fields
        writeln!(out, "{I}{I}try {{")?;
        writeln!(out, "{I}{I}{I}switch (u.unpackString()) {{")?;

        for (variant_name, variant) in &item.variants {
            if !matches!(variant.fields, Fields::Unit) {
                continue;
            }

            writeln!(
                out,
                "{I}{I}{I}{I}case \"{variant_name}\": return {name}{variant_name}();"
            )?;
        }

        writeln!(out, "{I}{I}{I}{I}case null: return null;")?;
        writeln!(out, "{I}{I}{I}{I}default: throw DecodeError();")?;

        writeln!(out, "{I}{I}{I}}}")?;
        writeln!(out, "{I}{I}}} on FormatException {{")?;

        // Variants with fields
        writeln!(
            out,
            "{I}{I}{I}if (u.unpackMapLength() != 1) throw DecodeError();"
        )?;
        writeln!(out, "{I}{I}{I}switch (u.unpackString()) {{")?;

        for (variant_name, variant) in &item.variants {
            if matches!(variant.fields, Fields::Unit) {
                continue;
            }

            writeln!(out, "{I}{I}{I}{I}case \"{variant_name}\":")?;

            if matches!(variant.fields, Fields::Named(_)) {
                writeln!(
                    out,
                    "{I}{I}{I}{I}{I}if (u.unpackListLength() != {}) throw DecodeError();",
                    variant.fields.len()
                )?;
            }
            writeln!(out, "{I}{I}{I}{I}{I}return {name}{variant_name}(")?;

            for (field_name, field) in &variant.fields {
                write!(out, "{I}{I}{I}{I}{I}{I}")?;

                if let Some(field_name) = field_name {
                    write!(out, "{}: ", AsLowerCamelCase(field_name))?;
                }

                DartType::try_from(&field.ty)?
                    .write_decode(out)
                    .with_context(|| {
                        format!(
                            "failed to generate decode for {name}::{variant_name}::{}",
                            field_name.unwrap_or(DEFAULT_FIELD_NAME)
                        )
                    })?;
                writeln!(out, ",")?;
            }

            writeln!(out, "{I}{I}{I}{I}{I});")?;
        }

        writeln!(out, "{I}{I}{I}{I}case null: return null;")?;
        writeln!(out, "{I}{I}{I}{I}default: throw DecodeError();")?;

        writeln!(out, "{I}{I}{I}}}")?;

        writeln!(out, "{I}{I}}}")?;
        writeln!(out, "{I}}}")?;
        writeln!(out)?;
    }

    writeln!(out, "}}")?;
    writeln!(out)?;

    for (variant_name, variant) in &item.variants {
        let full_name = format!("{name}{variant_name}");

        write_visibility(out, item.visibility)?;
        write_docs(out, "", &variant.docs)?;
        writeln!(out, "class {full_name} extends {name} {{")?;
        write_class_body(out, &full_name, &variant.fields)?;
        writeln!(out, "}}")?;
        writeln!(out)?;
    }

    Ok(())
}

fn write_struct(out: &mut dyn Write, name: &str, item: &Struct) -> Result<()> {
    write_docs(out, "", &item.docs)?;
    writeln!(out, "final class {name} {{")?;

    write_class_body(out, name, &item.fields)?;
    writeln!(out)?;

    // encode
    writeln!(out, "{I}void encode(Packer p) {{")?;

    if matches!(item.fields, Fields::Named(_)) {
        writeln!(out, "{I}{I}p.packListLength({});", item.fields.len())?;
    }

    for (field_name, field) in &item.fields {
        write!(out, "{I}{I}")?;
        DartType::try_from(&field.ty)?.write_encode(
            out,
            &field_name
                .map(|f| Cow::Owned(f.to_lower_camel_case()))
                .unwrap_or(Cow::Borrowed("value")),
        )?;
        writeln!(out, ";")?;
    }

    writeln!(out, "{I}}}")?;
    writeln!(out)?;

    // decode
    writeln!(out, "{I}static {name}? decode(Unpacker u) {{")?;

    match &item.fields {
        Fields::Named(fields) => {
            writeln!(out, "{I}{I}switch (u.unpackListLength()) {{")?;
            writeln!(out, "{I}{I}{I}case 0: return null;")?;
            writeln!(out, "{I}{I}{I}case {}: break;", fields.len())?;
            writeln!(out, "{I}{I}{I}default: throw DecodeError();")?;
            writeln!(out, "{I}{I}}}")?;

            writeln!(out, "{I}{I}return {name}(")?;

            for (field_name, field) in fields {
                write!(out, "{I}{I}{I}{}: ", AsLowerCamelCase(field_name))?;
                DartType::try_from(&field.ty)?.write_decode(out)?;
                writeln!(out, ",")?
            }

            writeln!(out, "{I}{I});")?;
        }
        Fields::Unnamed(field) => {
            let ty = DartType::try_from(&field.ty)?;

            match ty.try_into_nullable() {
                Ok(ty) => {
                    write!(out, "{I}{I}final value = ")?;
                    ty.write_decode(out)?;
                    writeln!(out, ";")?;

                    writeln!(out, "{I}{I}return value != null ? {name}(value) : null;")?;
                }
                Err(ty) => {
                    write!(out, "{I}{I}return {name}(")?;
                    ty.write_decode(out)?;
                    writeln!(out, ");")?;
                }
            }
        }
        Fields::Unit => todo!(),
    }

    writeln!(out, "{I}}}")?;

    if !item.fields.is_empty() {
        // operator ==
        writeln!(out)?;
        writeln!(out, "{I}@override")?;
        writeln!(out, "{I}operator==(Object other) =>")?;
        writeln!(out, "{I}{I}{I}other is {name} &&")?;

        for (index, (field_name, field)) in item.fields.iter().enumerate() {
            write!(
                out,
                "{I}{I}{I}{} == {}",
                ObjectWrapper::new(field_name, &field.ty).with_prefix("other."),
                ObjectWrapper::new(field_name, &field.ty)
            )?;

            if index < item.fields.len() - 1 {
                writeln!(out, " &&")?;
            } else {
                writeln!(out, ";")?;
            }
        }

        // hashCode
        writeln!(out)?;
        writeln!(out, "{I}@override")?;
        write!(out, "{I}int get hashCode => ")?;

        if item.fields.len() == 1 {
            let (field_name, field) = item.fields.iter().next().unwrap();

            writeln!(
                out,
                "{}.hashCode;",
                ObjectWrapper::new(field_name, &field.ty)
            )?;
        } else {
            writeln!(out, "Object.hash(")?;

            for (field_name, field) in &item.fields {
                writeln!(
                    out,
                    "{I}{I}{I}{I}{},",
                    ObjectWrapper::new(field_name, &field.ty),
                )?;
            }

            writeln!(out, "{I}{I}{I});")?;
        }

        match &item.fields {
            Fields::Unnamed(Field {
                ty: Type::Scalar(s),
                ..
            }) if s == "String" => {
                // toString
                writeln!(out)?;
                writeln!(out, "{I}@override")?;
                write!(out, "{I}String toString() => ")?;

                if item.secret {
                    write!(out, "'****'")?;
                } else {
                    write!(out, "{DEFAULT_FIELD_NAME}")?;
                }

                writeln!(out, ";")?;
            }
            _ => (),
        }
    }

    writeln!(out, "}}")?;
    writeln!(out)?;

    Ok(())
}

fn write_const(out: &mut dyn Write, name: &str, item: &Const) -> Result<()> {
    write_docs(out, "", &item.docs)?;
    writeln!(out, "int {} = {};", AsLowerCamelCase(name), item.value)?;
    writeln!(out)?;

    Ok(())
}

// Provides value based equality and hashCode impls for lists, leaves other types unchanged.
struct ObjectWrapper<'a> {
    name: &'a str,
    ty: &'a Type,
    prefix: &'a str,
}

impl<'a> ObjectWrapper<'a> {
    fn new(name: Option<&'a str>, ty: &'a Type) -> Self {
        Self {
            name: name.unwrap_or(DEFAULT_FIELD_NAME),
            ty,
            prefix: "",
        }
    }

    fn with_prefix(self, prefix: &'a str) -> Self {
        Self { prefix, ..self }
    }
}

impl fmt::Display for ObjectWrapper<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ty {
            Type::Vec(_) | Type::Bytes => write!(
                f,
                "_ListWrapper({}{})",
                self.prefix,
                AsLowerCamelCase(self.name)
            ),
            _ => write!(f, "{}{}", self.prefix, AsLowerCamelCase(self.name)),
        }
    }
}

fn write_exception(out: &mut dyn Write, item: &SimpleEnum) -> Result<()> {
    writeln!(out, "class OuisyncException implements Exception {{")?;

    writeln!(out, "{I}final ErrorCode code;")?;
    writeln!(out, "{I}final String message;")?;
    writeln!(out, "{I}final List<String> sources;")?;
    writeln!(out)?;

    writeln!(
        out,
        "{I}OuisyncException._(this.code, String? message, this.sources)"
    )?;
    writeln!(out, "{I}{I}{I}: message = message ?? code.toString() {{")?;
    writeln!(out, "{I}{I}assert(code != ErrorCode.ok);")?;
    writeln!(out, "{I}}}")?;
    writeln!(out)?;

    writeln!(out, "{I}factory OuisyncException(")?;
    writeln!(out, "{I}{I}ErrorCode code, [")?;
    writeln!(out, "{I}{I}String? message,")?;
    writeln!(out, "{I}{I}List<String> sources = const [],")?;
    writeln!(out, "{I}]) =>")?;
    writeln!(out, "{I}{I}switch (code) {{")?;

    for (variant_name, _) in &item.variants {
        if variant_name == "Ok" || variant_name == "Other" {
            writeln!(
                out,
                "{I}{I}{I}ErrorCode.{} => OuisyncException._(code, message, sources),",
                AsLowerCamelCase(variant_name)
            )?;
            continue;
        }

        writeln!(
            out,
            "{I}{I}{I}ErrorCode.{} => {}(message, sources),",
            AsLowerCamelCase(variant_name),
            variant_name
        )?;
    }

    writeln!(out, "{I}{I}}};")?;
    writeln!(out)?;

    writeln!(out, "{I}@override")?;
    writeln!(
        out,
        "{I}String toString() => [message].followedBy(sources).join(' → ');"
    )?;

    writeln!(out, "}}")?;
    writeln!(out)?;

    for (variant_name, variant) in &item.variants {
        if variant_name == "Ok" || variant_name == "Other" {
            continue;
        }

        write_docs(out, "", &variant.docs)?;
        writeln!(out, "class {variant_name} extends OuisyncException {{")?;
        writeln!(
            out,
            "{I}{variant_name}([String? message, List<String> sources = const[]])",
        )?;
        writeln!(
            out,
            "{I}{I}{I}: super._(ErrorCode.{}, message, sources);",
            AsLowerCamelCase(variant_name)
        )?;
        writeln!(out, "}}")?;
        writeln!(out)?;
    }

    Ok(())
}

fn write_api_class(
    out: &mut dyn Write,
    name: &str,
    handle: bool,
    request_variants: &[(String, RequestVariant)],
) -> Result<()> {
    writeln!(out, "class {name} {{")?;

    // fields
    writeln!(out, "{I}final Client client;")?;

    if handle {
        writeln!(out, "{I}final {name}Handle handle;")?;
    }

    writeln!(out)?;

    // constructor
    write!(out, "{I}{name}(this.client")?;

    if handle {
        write!(out, ", this.handle")?;
    }

    writeln!(out, ");")?;
    writeln!(out)?;

    let prefix = format!("{}_", name.to_snake_case());

    for (variant_name, variant) in request_variants {
        if variant.skip {
            continue;
        }

        // Streams are currently handled manually
        if variant.ret_stream_item.is_some() {
            continue;
        }

        let op_name = if let Some(op_name) = variant_name.strip_prefix(&prefix) {
            op_name.to_lower_camel_case()
        } else {
            continue;
        };

        // Return type
        let ret = match &variant.ret {
            Type::Result(ty, _) => ty,
            ty => ty,
        };
        // Return type with the "Handle" suffix stripped. Useful for mapping handles to their target
        // types (e.g., `RepositoryHandle` -> `Repository`).
        let ret_stripped = ret.strip_suffix("Handle");
        let response_variant_name = ret.to_response_variant_name();

        let ret = DartType::try_from(ret)?;
        let ret_stripped = ret_stripped.as_ref().map(DartType::try_from).transpose()?;

        let kw_args = use_keyword_args(name, &op_name);

        // Without keyword args, the trailing nullable args are optional (like in the other
        // languages), so adding a new nullable arg at the end doesn't break existing callers. But
        // only if there is also a required arg, so that e.g. `setQuota(null)` (which removes the
        // quota) can't be called as just `setQuota()` (like in Swift).
        let first_arg = if handle { 1 } else { 0 };
        let first_optional = if kw_args {
            None
        } else {
            variant
                .fields
                .iter()
                .enumerate()
                .skip(first_arg)
                .fold(None, |first, (index, (_, field))| match field.ty {
                    Type::Option(_) => first.or(Some(index)),
                    _ => None,
                })
                .filter(|first| *first > first_arg)
        };

        write_docs(out, I, &variant.docs)?;
        write!(
            out,
            "{I}Future<{}> {op_name}(",
            ret_stripped.as_ref().unwrap_or(&ret),
        )?;

        if kw_args {
            writeln!(out, "{{")?;
        } else {
            writeln!(out)?;
        }

        for (index, (arg_name, field)) in variant.fields.iter().enumerate() {
            if index == 0 && handle {
                continue;
            }

            let kw_arg = kw_args.then(|| KeywordArg::from(&field.ty));

            write!(out, "{I}{I}")?;

            if let Some(kw_arg) = kw_arg {
                write!(out, "{}", kw_arg.prefix())?;
            }

            write!(
                out,
                "{} {}",
                DartType::try_from(&field.ty)?,
                AsLowerCamelCase(arg_name.unwrap_or(DEFAULT_FIELD_NAME))
            )?;

            if let Some(kw_arg) = kw_arg {
                write!(out, "{}", kw_arg.suffix())?;
            }

            if first_optional == Some(index + 1) {
                writeln!(out, ", [")?;
            } else {
                writeln!(out, ",")?;
            }
        }

        write!(out, "{I}")?;

        if kw_args {
            write!(out, "}}")?;
        } else if first_optional.is_some() {
            write!(out, "]")?;
        }

        writeln!(out, ") async {{")?;

        writeln!(
            out,
            "{I}{I}final request = Request{}(",
            AsPascalCase(variant_name)
        )?;

        for (index, (arg_name, _)) in variant.fields.iter().enumerate() {
            let arg_name = AsLowerCamelCase(arg_name.unwrap_or(DEFAULT_FIELD_NAME));

            if index == 0 && handle {
                writeln!(out, "{I}{I}{I}{arg_name}: handle,",)?;
                continue;
            }

            writeln!(out, "{I}{I}{I}{arg_name}: {arg_name},")?;
        }

        writeln!(out, "{I}{I});")?;

        writeln!(out, "{I}{I}final response = await client.invoke(request);")?;
        writeln!(out, "{I}{I}switch (response) {{")?;

        match ret {
            DartType::Void => writeln!(out, "{I}{I}{I}case ResponseUnit(): return;")?,
            DartType::Nullable(_) => {
                write!(
                    out,
                    "{I}{I}{I}case Response{response_variant_name}(value: final value): return ",
                )?;

                match ret_stripped {
                    Some(DartType::Nullable(w)) => write!(out, "{w}(client, value)")?,
                    Some(_) => unreachable!(),
                    None => write!(out, "value")?,
                }

                writeln!(out, ";")?;
                writeln!(out, "{I}{I}{I}case ResponseNone(): return null;")?;
            }
            _ => {
                write!(
                    out,
                    "{I}{I}{I}case Response{response_variant_name}(value: final value): return ",
                )?;

                match ret_stripped {
                    Some(DartType::Scalar(w)) => write!(out, "{w}(client, value)")?,
                    Some(DartType::List(w)) => write!(out, "value.map((e) => {w}(client, e))")?,
                    Some(DartType::Map(_, w)) => {
                        write!(out, "value.map((k, v) => MapEntry(k, {w}(client, v)))")?
                    }
                    Some(_) => unreachable!(),
                    None => write!(out, "value")?,
                }

                writeln!(out, ";")?;
            }
        }

        writeln!(out, "{I}{I}{I}default: throw UnexpectedResponse();")?;
        writeln!(out, "{I}{I}}}")?;

        writeln!(out, "{I}}}")?;
        writeln!(out)?;
    }

    if handle {
        // operator ==
        writeln!(out, "{I}@override")?;
        writeln!(out, "{I}bool operator ==(Object other) =>")?;
        writeln!(out, "{I}{I}{I}other is {name} &&")?;
        writeln!(out, "{I}{I}{I}other.client == client &&")?;
        writeln!(out, "{I}{I}{I}other.handle == handle;")?;
        writeln!(out)?;

        // hashCode
        writeln!(out, "{I}@override")?;
        writeln!(out, "{I}int get hashCode => Object.hash(client, handle);")?;
        writeln!(out)?;

        // toString
        writeln!(out, "{I}@override")?;
        writeln!(out, "{I}String toString() => '$runtimeType($handle)';")?;
        writeln!(out)?;
    }

    writeln!(out, "}}")?;
    writeln!(out)?;

    Ok(())
}

fn use_keyword_args(class_name: &str, method_name: &str) -> bool {
    matches!(
        (class_name, method_name),
        ("Session", "createRepository" | "openRepository") | ("Repository", "share" | "setAccess")
    )
}

#[derive(Clone, Copy)]
enum KeywordArg {
    Required,
    Nullable,
    Bool,
}

impl<'a> From<&'a Type> for KeywordArg {
    fn from(ty: &'a Type) -> Self {
        match ty {
            Type::Option(_) => Self::Nullable,
            Type::Scalar(s) if s == "bool" => Self::Bool,
            _ => Self::Required,
        }
    }
}

impl KeywordArg {
    fn prefix(&self) -> &str {
        match self {
            Self::Required => "required ",
            Self::Nullable => "",
            Self::Bool => "",
        }
    }

    fn suffix(&self) -> &str {
        match self {
            Self::Required => "",
            Self::Nullable => "",
            Self::Bool => " = false",
        }
    }
}

fn write_class_body(out: &mut dyn Write, name: &str, fields: &Fields) -> Result<()> {
    // fields
    for (field_name, field) in fields {
        write_docs(out, I, &field.docs)?;
        write!(out, "{I}final ")?;
        write!(out, "{}", DartType::try_from(&field.ty)?)?;
        writeln!(
            out,
            " {};",
            AsLowerCamelCase(field_name.unwrap_or(DEFAULT_FIELD_NAME))
        )?;
    }

    if !fields.is_empty() {
        writeln!(out)?;
    }

    // constructor
    write!(out, "{I}{name}(")?;

    match fields {
        Fields::Named(fields) => {
            writeln!(out, "{{")?;

            for (field_name, _) in fields {
                writeln!(out, "{I}{I}required this.{},", AsLowerCamelCase(field_name))?;
            }

            write!(out, "{I}}}")?;
        }
        Fields::Unnamed(_) => {
            write!(out, "this.value")?;
        }
        Fields::Unit => (),
    }

    writeln!(out, ");")?;

    Ok(())
}

fn write_visibility(out: &mut dyn Write, visibility: Visibility) -> Result<()> {
    match visibility {
        Visibility::Public => (),
        Visibility::Private => writeln!(out, "/// @nodoc")?,
    }

    Ok(())
}

fn write_docs(out: &mut dyn Write, prefix: &str, docs: &Docs) -> Result<()> {
    for line in &docs.lines {
        writeln!(out, "{prefix}///{line}")?;
    }

    Ok(())
}

enum DartType {
    Void,
    Bytes,
    Scalar(DartScalar),
    Nullable(DartScalar),
    List(DartScalar),
    Map(DartScalar, DartScalar),
}

impl DartType {
    fn write_decode(&self, out: &mut dyn Write) -> Result<()> {
        match self {
            Self::Void => bail!("can't generate decode for void"),
            Self::Bytes => write!(out, "u.unpackBinary()")?,
            Self::Scalar(s) => s.write_decode_bang(out)?,
            Self::Nullable(s) => s.write_decode(out)?,
            Self::List(s) => {
                write!(out, "_decodeList(u, (u) => ")?;
                s.write_decode_bang(out)?;
                write!(out, ")")?;
            }
            Self::Map(k, v) => {
                write!(out, "_decodeMap(u, (u) => ")?;
                k.write_decode_bang(out)?;
                write!(out, ", (u) => ")?;
                v.write_decode_bang(out)?;
                write!(out, ")")?;
            }
        }

        Ok(())
    }

    fn write_encode(&self, out: &mut dyn Write, name: &str) -> Result<()> {
        match self {
            Self::Void => bail!("can't generate encode for void"),
            Self::Bytes => write!(out, "p.packBinary({name})")?,
            Self::Scalar(s) => s.write_encode(out, name)?,
            Self::Nullable(s) => {
                write!(out, "_encodeNullable(p, {name}, (p, e) => ")?;
                s.write_encode(out, "e")?;
                write!(out, ")")?;
            }
            Self::List(s) => {
                write!(out, "_encodeList(p, {name}, (p, e) => ")?;
                s.write_encode(out, "e")?;
                write!(out, ")")?;
            }
            Self::Map(k, v) => {
                write!(out, "_encodeMap(p, {name}, (p, k) => ")?;
                k.write_encode(out, "k")?;
                write!(out, ", (p, v) => ")?;
                v.write_encode(out, "v")?;
                write!(out, ")")?;
            }
        }

        Ok(())
    }

    fn try_into_nullable(self) -> Result<Self, Self> {
        match self {
            Self::Scalar(scalar) => Ok(Self::Nullable(scalar)),
            _ => Err(self),
        }
    }
}

impl<'a> TryFrom<&'a Type> for DartType {
    type Error = Error;

    fn try_from(ty: &'a Type) -> Result<Self, Self::Error> {
        match ty {
            Type::Scalar(name) => Ok(Self::Scalar(DartScalar::from(name.as_str()))),
            Type::Bytes => Ok(Self::Bytes),
            Type::Option(name) => Ok(Self::Nullable(DartScalar::from(name.as_str()))),
            Type::Vec(name) => Ok(Self::List(DartScalar::from(name.as_str()))),
            Type::Map(k, v) => Ok(Self::Map(
                DartScalar::from(k.as_str()),
                DartScalar::from(v.as_str()),
            )),
            Type::Unit => Ok(Self::Void),
            Type::Result(..) => bail!("unsupported type: {:?}", ty),
        }
    }
}

impl fmt::Display for DartType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Void => write!(f, "void"),
            Self::Bytes => write!(f, "List<int>"),
            Self::Scalar(s) => s.fmt(f),
            Self::Nullable(s) => write!(f, "{s}?"),
            Self::List(s) => write!(f, "List<{s}>"),
            Self::Map(k, v) => write!(f, "Map<{k}, {v}>"),
        }
    }
}

enum DartScalar {
    Int,
    Bool,
    String,
    DateTime,
    Duration,
    Other(String),
}

impl DartScalar {
    fn write_decode(&self, out: &mut dyn Write) -> Result<()> {
        match self {
            Self::Int => write!(out, "u.unpackInt()")?,
            Self::Bool => write!(out, "u.unpackBool()")?,
            Self::String => write!(out, "u.unpackString()")?,
            Self::DateTime => write!(out, "_decodeDateTime(u)")?,
            Self::Duration => write!(out, "_decodeDuration(u)")?,
            Self::Other(s) => write!(out, "{s}.decode(u)")?,
        }

        Ok(())
    }

    fn write_decode_bang(&self, out: &mut dyn Write) -> Result<()> {
        write!(out, "(")?;
        self.write_decode(out)?;
        write!(out, ")!")?;

        Ok(())
    }

    fn write_encode(&self, out: &mut dyn Write, name: &str) -> Result<()> {
        match self {
            Self::Int => write!(out, "p.packInt({name})")?,
            Self::Bool => write!(out, "p.packBool({name})")?,
            Self::String => write!(out, "p.packString({name})")?,
            Self::DateTime => write!(out, "_encodeDateTime(p, {name})")?,
            Self::Duration => write!(out, "_encodeDuration(p, {name})")?,
            Self::Other(_) => write!(out, "{name}.encode(p)")?,
        }

        Ok(())
    }
}

impl fmt::Display for DartScalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int => write!(f, "int"),
            Self::Bool => write!(f, "bool"),
            Self::String => write!(f, "String"),
            Self::DateTime => write!(f, "DateTime"),
            Self::Duration => write!(f, "Duration"),
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}

impl From<&'_ str> for DartScalar {
    fn from(name: &str) -> Self {
        match name {
            "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize" => {
                Self::Int
            }
            "bool" => Self::Bool,
            "PathBuf" | "PeerAddr" | "SocketAddr" | "String" => Self::String,
            "SystemTime" => Self::DateTime,
            "Duration" => Self::Duration,
            "StateMonitor" => Self::Other("StateMonitorNode".to_owned()),
            _ => Self::Other(name.to_owned()),
        }
    }
}

const I: &str = "  ";
const DEFAULT_FIELD_NAME: &str = "value";
