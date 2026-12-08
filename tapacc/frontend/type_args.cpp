#include "type_args.h"

#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/Basic/LangOptions.h"
#include "llvm/Support/raw_ostream.h"

namespace tapa::cc {

clang::QualType PeelType(clang::QualType type) {
  for (bool changed = true; changed;) {
    changed = false;
    if (const auto* ref = type->getAs<clang::ReferenceType>()) {
      type = ref->getPointeeType();
      changed = true;
    }
    if (const auto* subst = type->getAs<clang::SubstTemplateTypeParmType>()) {
      type = subst->getReplacementType();
      changed = true;
    }
  }
  return type;
}

const clang::TemplateArgument* GetTemplateArg(clang::QualType type,
                                              unsigned idx) {
  type = PeelType(type);

  // Prefer the as-written specialization type so type arguments keep their
  // source spelling (e.g. a typedef stays a typedef).
  if (const auto* spec = type->getAs<clang::TemplateSpecializationType>()) {
    const auto args = spec->template_arguments();
    if (idx < args.size()) return &args[idx];
  }
  if (const auto* record = type->getAs<clang::RecordType>()) {
    if (const auto* decl =
            llvm::dyn_cast<clang::ClassTemplateSpecializationDecl>(
                record->getDecl())) {
      const auto& args = decl->getTemplateArgs();
      if (idx < args.size()) return &args[idx];
    }
  }
  return nullptr;
}

std::optional<int64_t> IntTemplateArg(clang::QualType type, unsigned idx) {
  // Resolve via the canonical class-template specialization: unlike the
  // as-written `TemplateSpecializationType`, its arguments have non-type
  // parameters already evaluated to `Integral` (the as-written form stores
  // them as unevaluated `Expression`s).
  type = PeelType(type);
  const auto* record = type->getAs<clang::RecordType>();
  if (record == nullptr) return std::nullopt;
  const auto* spec =
      llvm::dyn_cast<clang::ClassTemplateSpecializationDecl>(record->getDecl());
  if (spec == nullptr) return std::nullopt;
  const auto& args = spec->getTemplateArgs();
  if (idx >= args.size()) return std::nullopt;
  const clang::TemplateArgument& arg = args[idx];
  if (arg.getKind() != clang::TemplateArgument::Integral) return std::nullopt;
  return arg.getAsIntegral().getSExtValue();
}

std::string TemplateArgName(const clang::TemplateArgument& arg) {
  std::string name;
  llvm::raw_string_ostream os(name);
  clang::LangOptions options;
  options.CPlusPlus = true;
  options.Bool = true;
  const clang::PrintingPolicy policy(options);
  arg.print(policy, os, /*IncludeType=*/false);
  return name;
}

uint32_t BitWidth(const clang::ASTContext& ctx, clang::QualType type) {
  return static_cast<uint32_t>(ctx.getTypeSize(type));
}

std::string ElementTypeName(const clang::ParmVarDecl* param) {
  if (const auto* arg = GetTemplateArg(param->getType(), 0)) {
    return TemplateArgName(*arg);
  }
  return "";
}

uint32_t ElementWidth(const clang::ParmVarDecl* param) {
  if (const auto* arg = GetTemplateArg(param->getType(), 0)) {
    if (arg->getKind() == clang::TemplateArgument::Type) {
      return BitWidth(param->getASTContext(), arg->getAsType());
    }
  }
  return 0;
}

int64_t ArraySize(const clang::ParmVarDecl* param) {
  return IntTemplateArg(param->getType(), 1).value_or(0);
}

std::optional<uint32_t> ArbitraryIntWidth(clang::QualType type) {
  type = PeelType(type).getCanonicalType();
  const auto* record = type->getAsRecordDecl();
  if (record == nullptr) return std::nullopt;
  const auto name = record->getQualifiedNameAsString();
  if (name != "tapa::u" && name != "tapa::i" && name != "ap_uint" &&
      name != "ap_int") {
    return std::nullopt;
  }
  const auto width = IntTemplateArg(type, 0);
  if (!width) return std::nullopt;
  return static_cast<uint32_t>(*width);
}

std::optional<AxisPacketInfo> AxisPacketType(const clang::ASTContext& ctx,
                                             clang::QualType type) {
  type = PeelType(type).getCanonicalType();
  const auto* record = type->getAsRecordDecl();
  if (record == nullptr || record->getQualifiedNameAsString() != "tapa::axis") {
    return std::nullopt;
  }
  const auto* arg0 = GetTemplateArg(type, 0);
  if (arg0 == nullptr || arg0->getKind() != clang::TemplateArgument::Type) {
    return std::nullopt;
  }
  const clang::QualType elem = arg0->getAsType();
  const uint32_t data_width = ArbitraryIntWidth(elem).value_or(
      elem->isIncompleteType() ? 0 : BitWidth(ctx, elem));
  return AxisPacketInfo{
      data_width,
      IntTemplateArg(type, 1).value_or(0),
      IntTemplateArg(type, 2).value_or(0),
      IntTemplateArg(type, 3).value_or(0),
  };
}

uint32_t StreamElementWidth(const clang::ParmVarDecl* param,
                            bool slash_axis_packets) {
  const auto* arg = GetTemplateArg(param->getType(), 0);
  if (arg == nullptr || arg->getKind() != clang::TemplateArgument::Type) {
    return 0;
  }
  const clang::QualType elem = arg->getAsType();
  if (slash_axis_packets) {
    if (const std::optional<AxisPacketInfo> axis =
            AxisPacketType(param->getASTContext(), elem)) {
      if (!axis->has_sideband_ids()) return axis->data_width;
      return elem->isIncompleteType() ? axis->data_width
                                      : BitWidth(param->getASTContext(), elem);
    }
  }
  if (const std::optional<uint32_t> width = ArbitraryIntWidth(elem)) {
    return *width;
  }
  return elem->isIncompleteType() ? 0 : BitWidth(param->getASTContext(), elem);
}

uint32_t ScalarWidth(const clang::ASTContext& ctx, clang::QualType type) {
  return ArbitraryIntWidth(type).value_or(BitWidth(ctx, type));
}

uint32_t AxisDataWidth(const clang::ParmVarDecl* param,
                       bool slash_axis_packets) {
  const uint32_t width = StreamElementWidth(param, slash_axis_packets);
  return (width + 7) / 8 * 8;
}

}  // namespace tapa::cc
