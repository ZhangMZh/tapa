#include "type_args.h"

#include <memory>
#include <string>

#include "gtest/gtest.h"

#include "clang/AST/ASTContext.h"
#include "clang/AST/Decl.h"
#include "clang/Frontend/ASTUnit.h"

#include "tapa_stub_decls.h"

namespace tapa::cc {
namespace {

// Keep the ASTUnit alive: the ParmVarDecl and its ASTContext live in it.
struct Built {
  std::unique_ptr<clang::ASTUnit> ast;
  const clang::ParmVarDecl* param = nullptr;
};

Built BuildParam(const std::string& signature) {
  ParsedProbe parsed = ParseProbe(signature);
  Built b{std::move(parsed.ast), FirstParamOf(parsed.fn)};
  EXPECT_NE(b.param, nullptr);
  return b;
}

TEST(TypeArgs, ElementTypeName) {
  auto b = BuildParam("void probe(tapa::mmap<const float> a);");
  EXPECT_EQ(ElementTypeName(b.param), "const float");
}

TEST(TypeArgs, IntegralArgs) {
  auto b = BuildParam("void probe(tapa::hmap<int, 2, 8> h);");
  // Channel counts / sizes must resolve through the canonical specialization;
  // the as-written path stores them as unevaluated expressions.
  EXPECT_EQ(IntTemplateArg(b.param->getType(), 1), 2);
  EXPECT_EQ(IntTemplateArg(b.param->getType(), 2), 8);
}

TEST(TypeArgs, IntArgMissingIsNullopt) {
  auto b = BuildParam("void probe(tapa::mmap<float> m);");
  // mmap has no integral parameter at index 1.
  EXPECT_EQ(IntTemplateArg(b.param->getType(), 1), std::nullopt);
}

TEST(TypeArgs, MissingArgIsNullNotAssert) {
  auto b = BuildParam("void probe(int n);");
  // A non-templated scalar has no template arguments: null, no crash.
  EXPECT_EQ(GetTemplateArg(b.param->getType(), 0), nullptr);
}

TEST(TypeArgs, ReferenceIsPeeled) {
  auto b = BuildParam("void probe(tapa::istream<float>& s);");
  const auto* arg = GetTemplateArg(b.param->getType(), 0);
  ASSERT_NE(arg, nullptr);
  EXPECT_EQ(TemplateArgName(*arg), "float");
}

TEST(TypeArgs, BitWidth) {
  auto b = BuildParam("void probe(unsigned long long n);");
  EXPECT_EQ(BitWidth(b.ast->getASTContext(), b.param->getType()), 64u);
}

TEST(TypeArgs, AxisPacketUsesPayloadWidthForTopStreams) {
  auto b = BuildParam(R"cpp(
    namespace tapa {
    template <int W>
    struct u {
      char storage[128];
    };
    template <typename T, int WUser = 0, int WId = 0, int WDest = 0>
    struct axis {
      T data;
      char sidebands[24];
    };
    }  // namespace tapa
    void probe(tapa::istream<tapa::axis<tapa::u<512>>>& s) { (void)s.read(); }
  )cpp");
  EXPECT_EQ(StreamElementWidth(b.param, /*slash_axis_packets=*/true), 512u);
  EXPECT_EQ(AxisDataWidth(b.param, /*slash_axis_packets=*/true), 512u);
  EXPECT_EQ(StreamElementWidth(b.param, /*slash_axis_packets=*/false),
            152u * 8u);
}

}  // namespace
}  // namespace tapa::cc
