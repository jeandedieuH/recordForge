import js from "@eslint/js"
import globals from "globals"
import reactHooks from "eslint-plugin-react-hooks"
import reactRefresh from "eslint-plugin-react-refresh"
import tseslint from "typescript-eslint"

export default tseslint.config(
  { ignores: ["dist", "build", "node_modules", "src-tauri/target"] },
  {
    extends: [js.configs.recommended, ...tseslint.configs.recommended],
    files: ["**/*.{ts,tsx}"],
    languageOptions: {
      ecmaVersion: 2020,
      globals: globals.browser,
    },
    plugins: {
      "react-hooks": reactHooks,
      "react-refresh": reactRefresh,
    },
    rules: {
      ...reactHooks.configs.recommended.rules,
      // react-hooks v7's recommended set is the React Compiler ruleset, but
      // this codebase does not compile with the React Compiler. The rules
      // below either only make sense when adopting the compiler
      // (preserve-manual-memoization, incompatible-library) or reject idioms
      // that are valid without it — latest-ref assignments during render
      // (refs), setState inside external-system sync effects
      // (set-state-in-effect), and component references looked up during
      // render (static-components). Re-enable them if the project ever
      // adopts the compiler; the remaining v7 rules (purity, immutability,
      // set-state-in-render, error-boundaries, …) stay on.
      "react-hooks/set-state-in-effect": "off",
      "react-hooks/refs": "off",
      "react-hooks/preserve-manual-memoization": "off",
      "react-hooks/incompatible-library": "off",
      "react-hooks/static-components": "off",
      "react-refresh/only-export-components": ["warn", { allowConstantExport: true }],
      "@typescript-eslint/no-unused-vars": [
        "error",
        { argsIgnorePattern: "^_", varsIgnorePattern: "^_" },
      ],
    },
  },
  // Test fixtures and mocks are often sourced from untyped JSON or third-party
  // shapes; requiring a narrower type for every fixture field adds boilerplate
  // without improving safety.
  {
    files: ["**/*.test.{ts,tsx}"],
    rules: {
      "@typescript-eslint/no-explicit-any": "off",
    },
  },
)
