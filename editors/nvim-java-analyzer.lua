-- Ready-to-use Neovim configuration for `java-analyzer`
-- Drop into your Neovim config (or source it instead of `jdtls-conf.lua`).
-- Works with Neovim 0.10+ built-in `vim.lsp.start` (zero extra plugin dependencies required!).

local M = {}

local root_markers = {
  "java-analyzer.json",
  "pom.xml",
  "settings.gradle",
  "settings.gradle.kts",
  "build.gradle",
  "build.gradle.kts",
  ".git",
}

local function find_root(fname)
  local found = vim.fs.find(root_markers, { path = fname, upward = true })[1]
  return found and vim.fs.dirname(found) or vim.fn.getcwd()
end

function M.setup(opts)
  opts = opts or {}
  local bin = opts.cmd or vim.fn.exepath("java-analyzer")
  if bin == "" then
    bin = vim.fn.expand("~/Workspace/java-analyzer/target/release/java-analyzer")
  end

  local group = vim.api.nvim_create_augroup("java_analyzer_lsp", { clear = true })

  vim.api.nvim_create_autocmd("FileType", {
    group = group,
    pattern = { "java" },
    callback = function(ev)
      local root_dir = find_root(ev.file)

      local capabilities = vim.lsp.protocol.make_client_capabilities()
      local ok_cmp, cmp_lsp = pcall(require, "cmp_nvim_lsp")
      if ok_cmp then
        capabilities = vim.tbl_deep_extend("force", capabilities, cmp_lsp.default_capabilities())
      end

      vim.lsp.start({
        name = "java-analyzer",
        cmd = { bin },
        root_dir = root_dir,
        capabilities = capabilities,
        init_options = vim.tbl_deep_extend("force", {
          enableLombok = true,
          enableJavacDiagnostics = true,
          enableInlayHints = true,
          maxJavacHeapMb = 256,
        }, opts.init_options or {}),
        on_attach = opts.on_attach,
      })
    end,
  })
end

return M
