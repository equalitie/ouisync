use anyhow::Result;
use heck::{AsPascalCase, AsSnakeCase};
use indoc::writedoc;
use ouisync_api_parser::{
    ComplexEnum, Const, Context, Docs, EnumRepr, Fields, Item, RequestVariant, SimpleEnum, Struct,
    ToResponseVariantName, Type,
};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::File,
    io::{self, Write},
    path::Path,
};

struct OutFiles<'a> {
    hpp: &'a mut dyn Write,
    cpp: &'a mut dyn Write,
    dsc: &'a mut dyn Write,
}

#[derive(Debug, Clone, Copy)]
enum MessageType {
    Request,
    Response,
}

#[derive(Debug, Clone, Copy)]
enum ItemType {
    Data,
    Message(MessageType),
}

impl ItemType {
    fn is_message(&self) -> bool {
        match self {
            Self::Data => false,
            Self::Message(_) => true,
        }
    }
}

pub(crate) fn generate(ctx: &Context, out_dir: &Path) -> Result<()> {
    const DO_NOT_EDIT_MESSAGE: &str = "// This file is auto generated. Do not edit.";

    let request_enum = ctx.request.to_enum();
    let response_enum = ctx.response.to_enum();

    let mut data_items: Vec<NamedItem> = ctx
        .items
        .iter()
        .map(|(name, item)| match item {
            Item::SimpleEnum(item) => NamedItem::SimpleEnum {
                item_type: ItemType::Data,
                name,
                item,
            },
            Item::ComplexEnum(item) => NamedItem::ComplexEnum {
                item_type: ItemType::Data,
                name,
                item,
            },
            Item::Struct(item) => NamedItem::Struct {
                item_type: ItemType::Data,
                name,
                item,
            },
            Item::Const(item) => NamedItem::Const {
                item_type: ItemType::Data,
                name,
                item,
            },
        })
        .chain([
            NamedItem::ComplexEnum {
                item_type: ItemType::Message(MessageType::Request),
                name: "Request",
                item: &request_enum,
            },
            NamedItem::ComplexEnum {
                item_type: ItemType::Message(MessageType::Response),
                name: "Response",
                item: &response_enum,
            },
        ])
        .collect();

    let mut api_items = [
        ApiClass {
            name: "Session",
            handle: false,
            variants: &ctx.request.variants,
        },
        ApiClass {
            name: "Repository",
            handle: true,
            variants: &ctx.request.variants,
        },
        ApiClass {
            name: "File",
            handle: true,
            variants: &ctx.request.variants,
        },
        ApiClass {
            name: "NetworkSocket",
            handle: true,
            variants: &ctx.request.variants,
        },
        ApiClass {
            name: "NetworkStream",
            handle: true,
            variants: &ctx.request.variants,
        },
    ];

    reorder(&mut data_items);
    reorder(&mut api_items);

    let mut data_hpp_file = File::create(out_dir.join("data.g.hpp"))?;
    let data_hpp = &mut data_hpp_file;

    let mut data_cpp_file = File::create(out_dir.join("data.g.cpp"))?;
    let data_cpp = &mut data_cpp_file;

    let mut data_dsc_file = File::create(out_dir.join("data_dsc.g.hpp"))?;
    let data_dsc = &mut data_dsc_file;

    let mut msg_hpp_file = File::create(out_dir.join("message.g.hpp"))?;
    let msg_hpp = &mut msg_hpp_file;

    let mut msg_cpp_file = File::create(out_dir.join("message.g.cpp"))?;
    let msg_cpp = &mut msg_cpp_file;

    let mut msg_dsc_file = File::create(out_dir.join("message_dsc.g.hpp"))?;
    let msg_dsc = &mut msg_dsc_file;

    writeln!(data_hpp, "{}", DO_NOT_EDIT_MESSAGE)?;
    writeln!(data_hpp)?;
    writeln!(data_hpp, "#pragma once")?;
    writeln!(data_hpp)?;
    writeln!(data_hpp, "#include <cstdint>")?;
    writeln!(data_hpp, "#include <optional>")?;
    writeln!(data_hpp, "#include <chrono>")?;
    writeln!(data_hpp, "#include <variant>")?;
    writeln!(data_hpp, "#include <vector>")?;
    writeln!(data_hpp)?;
    writeln!(data_hpp, "namespace {NAMESPACE} {{")?;
    writeln!(data_hpp)?;

    writeln!(data_dsc, "{}", DO_NOT_EDIT_MESSAGE)?;
    writeln!(data_dsc)?;
    writeln!(data_dsc, "#pragma once")?;
    writeln!(data_dsc)?;
    writeln!(data_dsc, "#include <ouisync/describe.hpp>")?;
    writeln!(data_dsc)?;
    writeln!(data_dsc, "namespace {NAMESPACE} {{")?;
    writeln!(data_dsc)?;
    writeln!(
        data_dsc,
        "template<typename Variant> struct VariantBuilder;"
    )?;
    writeln!(data_hpp)?;

    writeln!(data_cpp, "{}", DO_NOT_EDIT_MESSAGE)?;
    writeln!(data_cpp)?;
    writeln!(data_cpp, "#include <ouisync/data.hpp>")?;
    writeln!(data_cpp)?;
    writeln!(data_cpp, "namespace {NAMESPACE} {{")?;
    writeln!(data_cpp)?;

    writeln!(msg_hpp, "{}", DO_NOT_EDIT_MESSAGE)?;
    writeln!(msg_hpp)?;
    writeln!(msg_hpp, "#pragma once")?;
    writeln!(msg_hpp)?;
    writeln!(msg_hpp, "#include <cstdint>")?;
    writeln!(msg_hpp, "#include <optional>")?;
    writeln!(msg_hpp, "#include <string>")?;
    writeln!(msg_hpp, "#include <vector>")?;
    writeln!(msg_hpp, "#include <ouisync/data.hpp>")?;
    writeln!(msg_hpp)?;
    writeln!(msg_hpp, "namespace {NAMESPACE} {{")?;

    // Forward decls
    writeln!(msg_hpp, "class Client;")?;
    for api_item in &api_items {
        writeln!(msg_hpp, "class {};", api_item.name)?;
    }

    writeln!(msg_hpp)?;

    writeln!(msg_cpp, "{}", DO_NOT_EDIT_MESSAGE)?;
    writeln!(msg_cpp)?;
    writeln!(msg_cpp, "#include <ouisync/data.hpp>")?;
    writeln!(msg_cpp, "#include <ouisync/message.g.hpp>")?;
    writeln!(msg_cpp)?;
    writeln!(msg_cpp, "namespace {NAMESPACE} {{")?;
    writeln!(msg_cpp)?;

    writeln!(msg_dsc, "{}", DO_NOT_EDIT_MESSAGE)?;
    writeln!(msg_dsc)?;
    writeln!(msg_dsc, "#pragma once")?;
    writeln!(msg_dsc)?;
    writeln!(msg_dsc, "#include <ouisync/describe.hpp>")?;
    writeln!(msg_dsc)?;
    writeln!(msg_dsc, "namespace {NAMESPACE} {{")?;
    writeln!(msg_dsc)?;

    for item in &data_items {
        let mut out = if item.item_type().is_message() {
            OutFiles {
                hpp: msg_hpp,
                cpp: msg_cpp,
                dsc: msg_dsc,
            }
        } else {
            OutFiles {
                hpp: data_hpp,
                cpp: data_cpp,
                dsc: data_dsc,
            }
        };

        item.render(&mut out)?;
    }

    writeln!(data_hpp, "}} // namespace {NAMESPACE}")?;
    writeln!(data_cpp, "}} // namespace {NAMESPACE}")?;
    writeln!(data_dsc, "}} // namespace {NAMESPACE}")?;

    writeln!(msg_hpp, "}} // namespace {NAMESPACE}")?;
    writeln!(msg_cpp, "}} // namespace {NAMESPACE}")?;
    writeln!(msg_dsc, "}} // namespace {NAMESPACE}")?;

    let mut hpp_file = File::create(out_dir.join("api.g.hpp"))?;
    let out_hpp = &mut hpp_file;

    writeln!(out_hpp, "{}", DO_NOT_EDIT_MESSAGE)?;
    writeln!(out_hpp)?;
    writeln!(out_hpp, "#pragma once")?;
    writeln!(out_hpp)?;
    writeln!(out_hpp, "#include <ouisync/data.hpp>")?;
    writeln!(out_hpp, "#include <ouisync/client.hpp>")?;
    writeln!(out_hpp, "#include <boost/asio/spawn.hpp>")?;
    writeln!(out_hpp, "#include <boost/filesystem/path.hpp>")?;
    writeln!(out_hpp)?;
    writeln!(out_hpp, "namespace {NAMESPACE} {{")?;
    writeln!(out_hpp)?;

    for item in &api_items {
        write_api_class(out_hpp, item.name, item.handle, item.variants)?;
    }

    writeln!(out_hpp, "}} // namespace {NAMESPACE}")?;
    Ok(())
}

// Reorder items such that if item A uses item B, then B will be before A.
fn reorder(items: &mut [impl DependentItem]) {
    let mut seen: HashSet<String> = HashSet::new();

    let relevant: HashSet<_> = items.iter().map(|item| item.name().to_string()).collect();

    for i in 0..items.len() {
        let mut rendered: bool = false;

        for j in i..items.len() {
            // TODO: Sub optimal `.collect` because some maps have `String` and some have
            // `&String`.
            let uses: HashSet<_> = items[j].depends_on().iter().cloned().collect();
            let dependencies: HashSet<_> = uses.intersection(&relevant).cloned().collect();
            let can_render = dependencies.difference(&seen).next().is_none();

            if can_render {
                if i != j {
                    items.swap(i, j);
                }
                rendered = true;
                seen.insert(items[i].name().into());
                break;
            }
        }

        if !rendered {
            panic!("Iteration did not write any item");
        };
    }
}

fn write_simple_enum(out: &mut OutFiles<'_>, name: &str, item: &SimpleEnum) -> Result<()> {
    let repr = match item.repr {
        EnumRepr::U8 => "uint8_t",
        EnumRepr::U16 => "uint16_t",
        EnumRepr::U32 => "uint32_t",
        EnumRepr::U64 => "uint64_t",
    };

    let (name, is_error) = if name == "ErrorCode" {
        ("Service", true)
    } else {
        (name, false)
    };

    if is_error {
        writeln!(out.hpp, "namespace error {{")?;
        writeln!(out.cpp, "namespace error {{")?;
    }

    write_docs(out.hpp, "", &item.docs)?;
    writeln!(out.hpp, "enum class {name} : {repr} {{")?;

    for (variant_name, variant) in &item.variants {
        write_docs(out.hpp, I, &variant.docs)?;
        writeln!(
            out.hpp,
            "{I}{} = {},",
            AsSnakeCase(variant_name),
            variant.value
        )?;
    }

    writeln!(out.hpp, "}};")?;
    writeln!(out.hpp)?;

    // operator <<
    writeln!(
        out.hpp,
        "std::ostream& operator << (std::ostream&, const {name}&);"
    )?;

    writeln!(
        out.cpp,
        "std::ostream& operator << (std::ostream& os, const {name}& e) {{"
    )?;
    writeln!(out.cpp, "{I}switch (e) {{")?;

    for (variant_name, _variant) in &item.variants {
        writeln!(
            out.cpp,
            "{I}{I}case {name}::{0}: os << \"{0}\"; break;",
            AsSnakeCase(variant_name)
        )?;
    }

    writeln!(out.cpp, "{I}}}")?;
    writeln!(out.cpp, "{I}return os;")?;
    writeln!(out.cpp, "}}")?;

    if is_error {
        writeln!(out.hpp, "}} // namespace error")?;
        writeln!(out.cpp, "}} // namespace error")?;
    }

    writeln!(out.hpp)?;
    writeln!(out.cpp)?;

    if is_error {
        write_service_error_code(name, out.hpp, out.cpp, item)?;
    }

    writeln!(out.hpp)?;

    #[cfg_attr(any(), rustfmt::skip)]
    {
        let namespace_prefix = if is_error {
            "error::"
        } else {
            ""
        };

        writeln!(out.dsc, "template<> struct describe::Enum<{namespace_prefix}{name}> : std::true_type {{")?;
        writeln!(out.dsc, "{I}static bool is_valid({repr} v) {{")?;
        writeln!(out.dsc, "{I}{I}static const {repr} values[] = {{")?;
        for (variant_name, _variant) in &item.variants {
            writeln!(out.dsc, "{I}{I}{I}static_cast<{repr}>({namespace_prefix}{name}::{}),", AsSnakeCase(variant_name),)?;
        }
        writeln!(out.dsc, "{I}{I}}};")?;
        writeln!(out.dsc, "{I}{I}for (size_t i = 0; i != {}; ++i) {{", item.variants.len())?;
        writeln!(out.dsc, "{I}{I}{I}if (v == values[i]) return true;")?;
        writeln!(out.dsc, "{I}{I}}}")?;
        writeln!(out.dsc, "{I}{I}return false;")?;
        writeln!(out.dsc, "{I}}}")?;
        writeln!(out.dsc, "}};")?;
        writeln!(out.dsc)?;
    }

    Ok(())
}

enum FieldsParseType {
    Array,
    Direct,
}

impl FieldsParseType {
    fn new(fields: &Fields) -> Self {
        match fields {
            Fields::Named(_) => Self::Array,
            Fields::Unnamed(_) => Self::Direct,
            Fields::Unit => Self::Direct,
        }
    }
}

#[rustfmt::skip]
fn describe_struct<'a>(
    out: &mut dyn Write,
    name: &str,
    base_type: Option<&str>,
    parse_type: FieldsParseType,
    fields: impl Iterator<Item = &'a str> + Clone,
) -> Result<()> {
    let fields_type = match parse_type {
        FieldsParseType::Array => "ARRAY",
        FieldsParseType::Direct => "DIRECT",
    };

    let empty = base_type.is_none() && fields.clone().count() == 0;
    writeln!(out, "template<> struct describe::Struct<{name}> : std::true_type {{")?;
    writeln!(out, "{I}static const describe::FieldsType fields_type = describe::FieldsType::{fields_type};")?;
    writeln!(out, "{I}template<class Observer>")?;
    if !empty {
        writeln!(out, "{I}static void describe(Observer& o, {name}& v) {{")?;
    } else {
        // Prevent "unused variable" warnings.
        writeln!(out, "{I}static void describe(Observer&, {name}&) {{")?;
    }
    if let Some(base_type) = base_type {
        writeln!(out, "{I}{I}o.field(static_cast<{base_type}&>(v));")?;
    }
    for field_name in fields {
        writeln!(out, "{I}{I}o.field(v.{});", AsSnakeCase(field_name))?;
    }
    writeln!(out, "{I}}}")?;
    writeln!(out, "}};")?;
    Ok(())
}

fn write_complex_enum(
    out: &mut OutFiles<'_>,
    name: &str,
    item: &ComplexEnum,
    item_type: ItemType,
) -> Result<()> {
    write_docs(out.hpp, "", &item.docs)?;

    writeln!(out.hpp, "struct {name} {{")?;

    // variants
    for (variant_name, variant) in &item.variants {
        write_docs(out.hpp, I, &variant.docs)?;
        writeln!(out.hpp, "{I}struct {variant_name} {{")?;

        // Response traits
        if matches!(item_type, ItemType::Message(MessageType::Response)) {
            let ty = match &variant.fields {
                Fields::Unnamed(field) => Some(&field.ty),
                Fields::Unit => Some(&Type::Unit),
                Fields::Named(_) => None,
            };

            if let Some(ty) = ty {
                let api_ty = ty.strip_suffix("Handle");
                let cpp_ty = if variant_name == "None" {
                    CppType::Scalar(CppScalar::Local("std::nullopt_t".to_owned()))
                } else {
                    api_ty
                        .as_ref()
                        .map(CppType::new)
                        .unwrap_or_else(|| CppType::new(ty))
                        .modify(false, true)
                };

                writeln!(out.hpp, "{I}{I}using type = {cpp_ty};")?;
            }
        }

        // Request fields are references to the arguments of the api function, to avoid copying
        // them. That's safe only as long as the request is serialized before the arguments go away,
        // which is guaranteed only for requests the caller waits for (when using `yield_context`
        // or a similar completion token). Requests that aren't waited for store their fields by
        // value instead:
        //
        // - Stream requests: the subscription is returned right away, and the request may get
        //   serialized later (after any requests being sent at the time), when the arguments may
        //   already be gone.
        // - `Cancel`: sent by the client itself (e.g., when a `Subscription` is destroyed) without
        //   waiting for it. Its only field is a newtyped `u64`, so copying it is cheap anyway.
        let const_ref = matches!(item_type, ItemType::Message(MessageType::Request))
            && !variant.is_stream_request
            && variant_name != "Cancel";

        for (name, field) in &variant.fields {
            let ty = CppType::new(&field.ty);
            let ty = ty.modify(const_ref, true);
            let name = AsSnakeCase(name.unwrap_or(DEFAULT_FIELD_NAME));
            writeln!(out.hpp, "{I}{I}{} {};", ty, name)?;
        }

        writeln!(out.hpp, "{I}}};")?;
        writeln!(out.hpp)?;

        describe_struct(
            out.dsc,
            &format!("{name}::{variant_name}"),
            None,
            FieldsParseType::new(&variant.fields),
            variant.fields.default_named(DEFAULT_FIELD_NAME).names(),
        )?;
        writeln!(out.dsc)?;
    }

    writeln!(out.hpp, "{I}using {ALTERNATIVES_SUFFIX} = std::variant<")?;
    for (i, (variant_name, _variant)) in item.variants.iter().enumerate() {
        write!(out.hpp, "{I}{I}{variant_name}")?;
        if i != item.variants.len() - 1 {
            writeln!(out.hpp, ",")?;
        } else {
            writeln!(out.hpp)?;
        }
    }
    writeln!(out.hpp, "{I}>;")?;
    writeln!(out.hpp)?;

    writeln!(out.hpp, "{I}{ALTERNATIVES_SUFFIX} value;")?;
    writeln!(out.hpp)?;

    // `Request` is treated specially:
    //
    // Deleting default constructor because there is no meaningful default request (a default
    // constructed `Request` would be `Cancel` with a zero id) and it's not really needed.
    //
    // Also deleting move and copy assignment operators because some of the alternatives contain
    // const references.
    if matches!(item_type, ItemType::Message(MessageType::Request)) {
        writeln!(out.hpp, "{I}{name}() = delete;")?;
        writeln!(out.hpp, "{I}{name}& operator=({name}&&) = delete;")?;
        writeln!(out.hpp, "{I}{name}& operator=({name} const&) = delete;")?;
    } else {
        writeln!(out.hpp, "{I}{name}() = default;")?;
        writeln!(out.hpp, "{I}{name}& operator=({name}&&) = default;")?;
        writeln!(out.hpp, "{I}{name}& operator=({name} const&) = default;")?;
    }

    writedoc!(
        out.hpp,
        "
        {I}{name}({name}&&) = default;
        {I}{name}({name} const&) = default;

        {I}template<class T>
        {I}requires(
        {I}{I}!std::same_as<std::remove_cvref_t<T>, {name}> &&
        {I}{I}std::constructible_from<Alternatives, T>
        {I})
        {I}{name}(T&& v)
        {I}{I}: value(std::forward<T>(v)) {{}}

        {I}template<class T>
        {I}T& get() {{
        {I}{I}return std::get<T>(value);
        {I}}}

        {I}template<class T>
        {I}T* get_if() {{
        {I}{I}return std::get_if<T>(&value);
        {I}}}
        }};
        "
    )?;
    writeln!(out.hpp)?;

    for (variant_name, variant) in &item.variants {
        write_operators(out.hpp, &format!("{name}::{variant_name}"), &variant.fields)?;
    }

    writeln!(
        out.hpp,
        "inline bool operator == (const {name}& lhs, const {name}& rhs) {{"
    )?;
    writeln!(out.hpp, "{I}return lhs.value == rhs.value;")?;
    writeln!(out.hpp, "}}")?;
    writeln!(out.hpp)?;

    describe_struct(
        out.dsc,
        name,
        None,
        FieldsParseType::Direct,
        ["value"].into_iter(),
    )?;
    writeln!(out.dsc)?;

    #[cfg_attr(any(), rustfmt::skip)]
    {
        writeln!(out.dsc, "template<> struct VariantBuilder<{name}::{ALTERNATIVES_SUFFIX}> {{")?;
        writeln!(out.dsc, "{I}template<class AltBuilder>")?;
        writeln!(out.dsc, "{I}static {name}::Alternatives build(std::string_view name, const AltBuilder& builder) {{")?;
        for (variant_name, _variant) in &item.variants {
            writeln!(out.dsc, "{I}{I}if (name == \"{variant_name}\") {{")?;
            writeln!(out.dsc, "{I}{I}{I}return builder.template build<{name}::{variant_name}>();")?;
            writeln!(out.dsc, "{I}{I}}}")?;
        }
        writeln!(out.dsc)?;
        writeln!(out.dsc, "{I}{I}throw std::runtime_error(\"invalid variant name for {name}\");")?;
        writeln!(out.dsc, "{I}}}")?;
        writeln!(out.dsc, "}};")?;
        writeln!(out.dsc)?;
    }

    #[cfg_attr(any(), rustfmt::skip)]
    {
        writeln!(out.dsc, "std::string_view variant_name(const {name}::{ALTERNATIVES_SUFFIX}& variant);")?;
        writeln!(out.dsc)?;

        writeln!(out.cpp, "std::string_view variant_name(const {name}::{ALTERNATIVES_SUFFIX}& variant) {{")?;
        for (variant_name, _variant) in &item.variants {
            writeln!(out.cpp, "{I}if (std::get_if<{name}::{variant_name}>(&variant) != nullptr) {{")?;
            writeln!(out.cpp, "{I}{I}return std::string_view(\"{variant_name}\");")?;
            writeln!(out.cpp, "{I}}}")?;
        }
        writeln!(out.cpp, "{I}throw std::bad_cast();")?;
        writeln!(out.cpp, "}}")?;
        writeln!(out.cpp)?;
    }

    Ok(())
}

fn write_struct(out: &mut OutFiles<'_>, name: &str, item: &Struct) -> Result<()> {
    write_docs(out.hpp, "", &item.docs)?;

    writeln!(out.hpp, "struct {name} {{")?;
    write!(out.hpp, "{}", DefineVariables::new(1, &item.fields))?;

    writeln!(out.hpp, "}};")?; // struct end
    writeln!(out.hpp)?;

    write_operators(out.hpp, name, &item.fields)?;

    describe_struct(
        out.dsc,
        name,
        None,
        FieldsParseType::new(&item.fields),
        item.fields.default_named(DEFAULT_FIELD_NAME).names(),
    )?;

    writeln!(out.dsc)?;

    Ok(())
}

fn write_const(out: &mut OutFiles<'_>, name: &str, item: &Const) -> Result<()> {
    write_docs(out.hpp, "", &item.docs)?;
    writeln!(out.hpp, "const int64_t {} = {};", name, item.value)?;
    writeln!(out.hpp)?;

    Ok(())
}

fn write_service_error_code(
    name: &str,
    hpp: &mut dyn Write,
    cpp: &mut dyn Write,
    item: &SimpleEnum,
) -> Result<()> {
    writeln!(hpp, "const char* error_message(error::{name} ec) noexcept;")?;
    writeln!(hpp)?;

    writeln!(
        cpp,
        "const char* error_message(error::{name} ec) noexcept {{"
    )?;
    writeln!(cpp, "{I}switch (ec) {{")?;
    for (variant_name, _variant) in &item.variants {
        writeln!(
            cpp,
            "{I}{I}case error::{name}::{}: return \"{variant_name}\";",
            AsSnakeCase(variant_name)
        )?;
    }
    writeln!(cpp, "{I}{I}default: return \"UnknownError\";")?;
    writeln!(cpp, "{I}}}")?;
    writeln!(cpp, "}}")?;
    writeln!(cpp)?;

    Ok(())
}

fn write_api_class(
    out_hpp: &mut dyn Write,
    name: &str,
    handle: bool,
    request_variants: &[(String, RequestVariant)],
) -> Result<()> {
    writeln!(out_hpp, "class {name} {{")?;
    writeln!(out_hpp, "private:")?;

    writeln!(
        out_hpp,
        "{I}template<typename Variant> friend Variant::type extract(Response, std::shared_ptr<Client>);"
    )?;
    writeln!(out_hpp)?;

    // Members
    writeln!(out_hpp, "{I}std::shared_ptr<Client> client;")?;

    if handle {
        writeln!(out_hpp, "{I}{name}Handle handle;")?;
    }
    writeln!(out_hpp)?;

    // constructor
    write!(out_hpp, "{I}explicit {name}(std::shared_ptr<Client> client")?;

    if handle {
        write!(out_hpp, ", {name}Handle handle")?;
    }

    writeln!(out_hpp, ") :")?;
    write!(out_hpp, "{I}{I}client(std::move(client))")?;

    if handle {
        writeln!(out_hpp, ",")?;
        writeln!(out_hpp, "{I}{I}handle(std::move(handle))")?;
    } else {
        writeln!(out_hpp)?;
    }

    writeln!(out_hpp, "{I}{{}}")?;

    writeln!(out_hpp)?;
    writeln!(out_hpp, "public:")?;
    writeln!(out_hpp, "{I}{name}() {{}}")?;
    writeln!(out_hpp, "{I}{name}(const {name}&) = delete;")?;
    writeln!(out_hpp, "{I}{name}({name}&&) = default;")?;
    writeln!(out_hpp, "{I}{name}& operator = (const {name}&) = delete;")?;
    writeln!(out_hpp, "{I}{name}& operator = ({name}&&) = default;")?;
    writeln!(out_hpp)?;

    // `operator bool` to check whether the object is in valid state (e.g., not default-constructed,
    // or moved-from).
    writeln!(out_hpp, "{I}explicit operator bool() const noexcept {{")?;
    writeln!(out_hpp, "{I}{I}return (bool) client;")?;
    writeln!(out_hpp, "{I}}}")?;
    writeln!(out_hpp)?;

    // get_executor
    writeln!(
        out_hpp,
        "{I}using executor_type = boost::asio::any_io_executor;"
    )?;
    writeln!(out_hpp)?;
    writeln!(out_hpp, "{I}executor_type get_executor() {{")?;
    writeln!(
        out_hpp,
        "{I}{I}return client ? client->get_executor() : executor_type{{}};"
    )?;
    writeln!(out_hpp, "{I}}}")?;
    writeln!(out_hpp)?;

    writeln!(out_hpp, "public:")?;

    if name == "Session" {
        let docs_lines = [
            " Connect to the Ouisync service and return Session on success. Throws on failure.",
            "",
            " config_dir_path: Path to a directory created by Ouisync service",
            "                  containing local_endpoint.conf file.",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();

        write_docs(out_hpp, I, &Docs { lines: docs_lines })?;
        writedoc!(
            out_hpp,
            "
            {I}template<typename CompletionToken>
            {I}requires boost::asio::completion_token_for<
            {I}{I}CompletionToken,
            {I}{I}void(boost::system::error_code, Session)
            {I}>
            {I}static auto connect(
            {I}{I}const boost::asio::any_io_executor& exec,
            {I}{I}const boost::filesystem::path& config_dir,
            {I}{I}CompletionToken token
            {I}) {{
            {I}{I}return boost::asio::async_initiate<
            {I}{I}{I}CompletionToken,
            {I}{I}{I}void(boost::system::error_code, Session)
            {I}{I}>
            {I}{I}(
            {I}{I}{I}[&](auto handler) {{
            {I}{I}{I}{I}ouisync::Client::connect(
            {I}{I}{I}{I}{I}exec,
            {I}{I}{I}{I}{I}config_dir,
            {I}{I}{I}{I}{I}[handler = std::move(handler)]
            {I}{I}{I}{I}{I}(boost::system::error_code ec, std::shared_ptr<Client> client) mutable {{
            {I}{I}{I}{I}{I}{I}handler(ec, Session(std::move(client)));
            {I}{I}{I}{I}{I}}}
            {I}{I}{I}{I});
            {I}{I}{I}}},
            {I}{I}{I}token
            {I}{I});
            {I}}}

            "
        )?;

        writedoc!(
            out_hpp,
            "
            {I}template<typename CompletionToken>
            {I}requires
            {I}{I}boost::asio::completion_token_for<
            {I}{I}{I}CompletionToken,
            {I}{I}{I}void(boost::system::error_code, Session)
            {I}{I}> &&
            {I}{I}std::convertible_to<
            {I}{I}{I}boost::asio::associated_executor_t<CompletionToken>,
            {I}{I}{I}boost::asio::any_io_executor
            {I}{I}>
            {I}static auto connect(
            {I}{I}const boost::filesystem::path& config_dir,
            {I}{I}CompletionToken token
            {I}) {{
            {I}{I}return connect(boost::asio::get_associated_executor(token), config_dir, token);
            {I}}}

            "
        )?;
    }

    // These are C++ keywords, so can't be used as function names
    let op_rename = HashMap::from([
        ("delete", "delete_repository"),
        ("export", "export_repository"),
    ]);

    let prefix = format!("{}_", AsSnakeCase(name));

    for (variant_name, variant) in request_variants {
        if variant.skip {
            continue;
        }

        let Some(op_name) = variant_name.strip_prefix(&prefix) else {
            continue;
        };

        let op_name = AsSnakeCase(*op_rename.get(&op_name).unwrap_or(&op_name));

        write_docs(out_hpp, I, &variant.docs)?;

        let ret = if let Some(ty) = &variant.ret_stream_item {
            ty
        } else {
            &variant.ret
        };
        let ret = match ret {
            Type::Result(ty, _) => ty,
            ty => ty,
        };

        if variant.ret_stream_item.is_some() {
            writeln!(out_hpp)?;
            writeln!(
                out_hpp,
                "{I}Subscription<Response::{}> {op_name}(",
                ret.to_response_variant_name()
            )?;
        } else {
            // Return type
            // Return type with the "Handle" suffix stripped. Useful for mapping handles to their target
            // types (e.g., `RepositoryHandle` -> `Repository`).
            let ret_stripped = ret.strip_suffix("Handle");
            let ret_cpp = ret_stripped
                .as_ref()
                .map(CppType::new)
                .unwrap_or_else(|| CppType::new(ret));

            writedoc!(
                out_hpp,
                "
                {I}template<
                {I}    boost::asio::completion_token_for<typename detail::InvokeSig<{ret_cpp}>::type> CompletionToken
                {I}>
                {I}auto {op_name}(
                "
            )?;
        }

        let fields = variant
            .fields
            .iter()
            .skip(if handle { 1 } else { 0 })
            .map(|(opt_name, field)| {
                (
                    format!("{}", AsSnakeCase(opt_name.unwrap_or(DEFAULT_FIELD_NAME))),
                    CppType::new(&field.ty),
                )
            })
            .chain(if variant.ret_stream_item.is_some() {
                None
            } else {
                Some((
                    "completion_token".into(),
                    CppType::Scalar(CppScalar::CompletionToken),
                ))
            });

        for (i, (name, field)) in fields.enumerate() {
            if i > 0 {
                writeln!(out_hpp, ",")?;
            }

            write!(out_hpp, "{I}{I}{} {}", field.modify(true, false), name,)?;
        }

        writeln!(out_hpp)?;
        writeln!(out_hpp, "{I}) {{")?;

        // request
        write!(
            out_hpp,
            "{I}{I}auto request = Request::{}",
            AsPascalCase(variant_name)
        )?;

        if !variant.fields.is_empty() {
            writeln!(out_hpp, "{{")?;

            for (index, (arg_name, _)) in variant.fields.iter().enumerate() {
                let arg_name = AsSnakeCase(arg_name.unwrap_or(DEFAULT_FIELD_NAME));

                if index == 0 && handle {
                    writeln!(out_hpp, "{I}{I}{I}handle,")?;
                    continue;
                }

                writeln!(out_hpp, "{I}{I}{I}{arg_name},")?;
            }

            writeln!(out_hpp, "{I}{I}}};")?;
        } else {
            writeln!(out_hpp, "();")?;
        }

        // response
        if variant.ret_stream_item.is_some() {
            writeln!(
                out_hpp,
                "{I}{I}return client->subscribe<Response::{}>(std::move(request));",
                ret.to_response_variant_name()
            )?;
        } else {
            writeln!(
                out_hpp,
                "{I}{I}return client->invoke<Response::{}>(std::move(request), std::move(completion_token));",
                ret.to_response_variant_name(),
            )?;
        }

        writeln!(out_hpp, "{I}}}")?;
        writeln!(out_hpp)?;
    }

    // TODO
    //// equals + hashCode + toString
    //if let Some((inner_name, _)) = inner {
    //    writeln!(out_hpp, "{I}override fun equals(other: Any?): Boolean =")?;
    //    writeln!(
    //        out_hpp,
    //        "{I}{I}other is {name} && client == other.client && {inner_name} == other.{inner_name}"
    //    )?;

    //    writeln!(out_hpp)?;
    //    writeln!(
    //        out_hpp,
    //        "{I}override fun hashCode(): Int = Objects.hash(client, {inner_name})"
    //    )?;

    //    writeln!(out_hpp)?;
    //    writeln!(
    //        out_hpp,
    //        "{I}override fun toString(): String = \"${{this::class.simpleName}}(${inner_name})\""
    //    )?;
    //}

    writeln!(out_hpp, "}};")?;
    writeln!(out_hpp)?;

    Ok(())
}

fn write_docs(out: &mut dyn Write, prefix: &str, docs: &Docs) -> io::Result<()> {
    if docs.lines.is_empty() {
        return Ok(());
    }

    writeln!(out, "{prefix}/**")?;

    for line in &docs.lines {
        writeln!(out, "{prefix} *{line}")?;
    }

    writeln!(out, "{prefix} */")?;

    Ok(())
}

fn write_operators(out: &mut dyn Write, name: &str, fields: &Fields) -> io::Result<()> {
    writeln!(
        out,
        "inline bool operator == (const {name}& lhs, const {name}& rhs) {{"
    )?;

    if fields.is_empty() {
        // suppress unused warnings
        writeln!(out, "{I}(void) lhs; (void) rhs;")?;
        writeln!(out, "{I}return true;")?;
    } else {
        write!(out, "{I}return ")?;

        for (i, (field_name, _)) in fields.iter().enumerate() {
            let field_name = AsSnakeCase(field_name.unwrap_or(DEFAULT_FIELD_NAME));

            if i > 0 {
                write!(out, " && ")?;
            }

            write!(out, "lhs.{} == rhs.{}", field_name, field_name)?;
        }

        writeln!(out, ";")?;
    }

    writeln!(out, "}}")?;
    writeln!(out)?;

    writeln!(
        out,
        "inline bool operator != (const {name}& lhs, const {name}& rhs) {{"
    )?;
    writeln!(out, "{I}return !(lhs == rhs);")?;
    writeln!(out, "}}")?;
    writeln!(out)?;

    Ok(())
}

#[derive(Debug, Clone)]
struct ApiClass<'a> {
    name: &'a str,
    handle: bool,
    variants: &'a Vec<(String, RequestVariant)>,
}

#[derive(Debug, Clone)]
enum NamedItem<'a> {
    SimpleEnum {
        item_type: ItemType,
        name: &'a str,
        item: &'a SimpleEnum,
    },
    ComplexEnum {
        item_type: ItemType,
        name: &'a str,
        item: &'a ComplexEnum,
    },
    Struct {
        item_type: ItemType,
        name: &'a str,
        item: &'a Struct,
    },
    Const {
        item_type: ItemType,
        name: &'a str,
        item: &'a Const,
    },
}

impl<'a> NamedItem<'a> {
    fn name(&self) -> &'a str {
        match self {
            Self::SimpleEnum { name, .. } => name,
            Self::ComplexEnum { name, .. } => name,
            Self::Struct { name, .. } => name,
            Self::Const { name, .. } => name,
        }
    }

    fn item_type(&self) -> ItemType {
        match self {
            Self::SimpleEnum { item_type, .. } => *item_type,
            Self::ComplexEnum { item_type, .. } => *item_type,
            Self::Struct { item_type, .. } => *item_type,
            Self::Const { item_type, .. } => *item_type,
        }
    }

    fn render(&self, out: &mut OutFiles<'_>) -> Result<()> {
        match self {
            Self::SimpleEnum {
                name,
                item,
                item_type: _,
            } => {
                write_simple_enum(out, name, item)?;
            }
            Self::ComplexEnum {
                name,
                item,
                item_type,
            } => {
                write_complex_enum(out, name, item, *item_type)?;
            }
            Self::Struct {
                name,
                item,
                item_type: _,
            } => {
                write_struct(out, name, item)?;
            }
            Self::Const {
                name,
                item,
                item_type: _,
            } => {
                write_const(out, name, item)?;
            }
        }
        Ok(())
    }
}

trait DependentItem {
    fn name(&self) -> &str;
    // List Ouisync types that this item uses (depends on).
    fn depends_on(&self) -> HashSet<String>;
}

impl<'a> DependentItem for NamedItem<'a> {
    fn name(&self) -> &str {
        self.name()
    }

    fn depends_on(&self) -> HashSet<String> {
        match self {
            Self::ComplexEnum { item, .. } => item
                .variants
                .iter()
                .flat_map(|(_name, variant)| {
                    variant
                        .fields
                        .iter()
                        .map(|(_name, field)| &field.ty)
                        .flat_map(decompose)
                })
                .collect(),
            Self::Struct { item, .. } => item
                .fields
                .iter()
                .flat_map(|(_name, field)| decompose(&field.ty))
                .collect(),
            Self::SimpleEnum { .. } | Self::Const { .. } => Default::default(),
        }
    }
}

impl<'a> DependentItem for ApiClass<'a> {
    fn name(&self) -> &str {
        self.name
    }

    fn depends_on(&self) -> HashSet<String> {
        let prefix = format!("{}_", AsSnakeCase(self.name));
        self.variants
            .iter()
            .filter(|(name, _variant)| name.strip_prefix(&prefix).is_some())
            .flat_map(|(_name, variant)| decompose(&variant.ret))
            .map(|ret_type| ret_type.strip_suffix("Handle").unwrap_or(&ret_type).into())
            .filter(|ty_name: &String| !ty_name.contains("subscribe"))
            .collect()
    }
}

#[derive(Clone)]
enum CppType {
    Scalar(CppScalar),
    Option(CppScalar),
    Vec(CppScalar),
    Map(CppScalar, CppScalar),
    Modified {
        const_ref: bool,
        namespaced: bool,
        inner: Box<CppType>,
    },
}

impl CppType {
    fn new(ty: &Type) -> Self {
        match ty {
            Type::Unit => CppType::Scalar(CppScalar::Unit),
            Type::Scalar(ty_str) => CppType::Scalar(CppScalar::new(ty_str)),
            Type::Option(ty_str) => CppType::Option(CppScalar::new(ty_str)),
            Type::Result(_ty, _ty_str) => unreachable!(),
            Type::Vec(ty_str) => CppType::Vec(CppScalar::new(ty_str)),
            Type::Map(ty1_str, ty2_str) => {
                CppType::Map(CppScalar::new(ty1_str), CppScalar::new(ty2_str))
            }
            Type::Bytes => CppType::Scalar(CppScalar::Bytes),
        }
    }

    fn modify(&self, const_ref: bool, namespaced: bool) -> CppType {
        match self {
            Self::Modified { inner, .. } => Self::Modified {
                const_ref,
                namespaced,
                inner: inner.clone(),
            },
            _ => Self::Modified {
                const_ref,
                namespaced,
                inner: Box::new(self.clone()),
            },
        }
    }
}

impl fmt::Display for CppType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scalar(s) => write!(f, "{}", s),
            Self::Option(s) => write!(f, "std::optional<{}>", s),
            Self::Vec(s) => write!(f, "std::vector<{}>", s),
            Self::Map(k, v) => write!(f, "std::map<{}, {}>", k, v),
            Self::Modified {
                const_ref,
                namespaced,
                inner,
            } => match &**inner {
                Self::Scalar(s) => {
                    if *const_ref && s.is_copy_expensive() {
                        write!(f, "const {}&", s.modify(*namespaced))
                    } else {
                        write!(f, "{}", s.modify(*namespaced))
                    }
                }
                Self::Option(s) => {
                    if !const_ref {
                        write!(f, "std::optional<{}>", s.modify(*namespaced))
                    } else {
                        write!(f, "const std::optional<{}>&", s.modify(*namespaced))
                    }
                }
                Self::Vec(s) => {
                    if !const_ref {
                        write!(f, "std::vector<{}>", s.modify(*namespaced))
                    } else {
                        write!(f, "const std::vector<{}>&", s.modify(*namespaced))
                    }
                }
                Self::Map(s1, s2) => {
                    if !const_ref {
                        write!(
                            f,
                            "std::map<{}, {}>",
                            s1.modify(*namespaced),
                            s2.modify(*namespaced)
                        )
                    } else {
                        write!(
                            f,
                            "const std::map<{}, {}>&",
                            s2.modify(*namespaced),
                            s2.modify(*namespaced)
                        )
                    }
                }
                Self::Modified { .. } => unreachable!(),
            },
        }
    }
}

#[derive(Clone)]
enum CppScalar {
    Unit,
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    U64,
    I64,
    Usize,
    Bool,
    Duration,
    SystemTime,
    String,
    Bytes,
    Local(String),
    Modified {
        namespaced: bool,
        inner: Box<CppScalar>,
    },
    CompletionToken,
}

impl CppScalar {
    fn new(ty: &str) -> Self {
        match ty {
            "u8" => Self::U8,
            "i8" => Self::I8,
            "u16" => Self::U16,
            "i16" => Self::I16,
            "u32" => Self::U32,
            "i32" => Self::I32,
            "u64" => Self::U64,
            "i64" => Self::I64,
            "usize" => Self::Usize,
            "isize" => todo!(),
            "bool" => Self::Bool,
            "Duration" => Self::Duration,
            "SystemTime" => Self::SystemTime,
            "PathBuf" | "PeerAddr" | "SocketAddr" | "String" => Self::String,
            "StateMonitor" => Self::Local("StateMonitorNode".into()),
            _ => Self::Local(ty.into()),
        }
    }

    fn modify(&self, namespaced: bool) -> CppScalar {
        match self {
            Self::Modified { inner, .. } => Self::Modified {
                namespaced,
                inner: inner.clone(),
            },
            _ => Self::Modified {
                namespaced,
                inner: Box::new(self.clone()),
            },
        }
    }

    fn is_copy_expensive(&self) -> bool {
        match self {
            Self::Unit => false,
            Self::U8 => false,
            Self::I8 => false,
            Self::U16 => false,
            Self::I16 => false,
            Self::U32 => false,
            Self::I32 => false,
            Self::U64 => false,
            Self::I64 => false,
            Self::Usize => false,
            Self::Bool => false,
            Self::Duration => false,
            Self::SystemTime => false,
            Self::String => true,
            Self::Bytes => true,
            Self::Local(_) => true,
            Self::Modified { inner, .. } => inner.is_copy_expensive(),
            Self::CompletionToken => false,
        }
    }
}

impl fmt::Display for CppScalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unit => write!(f, "void"),
            Self::U8 => write!(f, "unt8_t"),
            Self::I8 => write!(f, "int8_t"),
            Self::U16 => write!(f, "uint16_t"),
            Self::I16 => write!(f, "int16_t"),
            Self::U32 => write!(f, "unt32_t"),
            Self::I32 => write!(f, "int32_t"),
            Self::U64 => write!(f, "uint64_t"),
            Self::I64 => write!(f, "int64_t"),
            Self::Usize => write!(f, "size_t"),
            Self::Bool => write!(f, "bool"),
            Self::Duration => write!(f, "std::chrono::milliseconds"),
            Self::SystemTime => write!(f, "std::chrono::time_point<std::chrono::system_clock>"),
            Self::String => write!(f, "std::string"),
            Self::Bytes => write!(f, "std::vector<uint8_t>"),
            Self::Local(v) => write!(f, "{v}"),
            Self::Modified { namespaced, inner } => {
                if !namespaced {
                    write!(f, "{inner}")
                } else {
                    match &**inner {
                        Self::Local(v) => write!(f, "ouisync::{v}"),
                        _ => write!(f, "{inner}"),
                    }
                }
            }
            Self::CompletionToken => write!(f, "CompletionToken"),
        }
    }
}

const NAMESPACE: &str = "ouisync";
const I: &str = "    ";
const DEFAULT_FIELD_NAME: &str = "value";
const ALTERNATIVES_SUFFIX: &str = "Alternatives";

fn decompose(ty: &Type) -> HashSet<String> {
    match ty {
        Type::Unit => Default::default(),
        Type::Scalar(ty_str) => [ty_str.clone()].into_iter().collect(),
        Type::Option(ty_str) => [ty_str.clone()].into_iter().collect(),
        Type::Result(ty, ty_str) => decompose(ty).iter().chain([ty_str]).cloned().collect(),
        Type::Vec(ty_str) => [ty_str.clone()].into_iter().collect(),
        Type::Map(ty1_str, ty2_str) => [ty1_str.clone(), ty2_str.clone()].into_iter().collect(),
        Type::Bytes => Default::default(),
    }
}

// fmt::Display utilities

struct Indent(u8);

impl fmt::Display for Indent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for _ in 0..self.0 {
            write!(f, "{}", I)?;
        }
        Ok(())
    }
}

struct DefineVariables<'a> {
    indent: u8,
    fields: &'a Fields,
}

impl<'a> DefineVariables<'a> {
    fn new(indent: u8, fields: &'a Fields) -> Self {
        Self { indent, fields }
    }
}

impl fmt::Display for DefineVariables<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, field) in self.fields {
            writeln!(
                f,
                "{}{} {};",
                Indent(self.indent),
                CppType::new(&field.ty),
                AsSnakeCase(name.unwrap_or(DEFAULT_FIELD_NAME))
            )?;
        }
        Ok(())
    }
}
