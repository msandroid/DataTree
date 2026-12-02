const { spawn, spawnSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const https = require("node:https");
const path = require("node:path");
const vscode = require("vscode");

const GITHUB_RELEASE_API = "https://api.github.com/repos/msandroid/DataTree/releases/latest";

let lastSummary = null;
let statusItem;
let bootstrapPromise = null;

function exeSuffix() {
  return process.platform === "win32" ? ".exe" : "";
}

function storageBinDir(context) {
  return path.join(context.globalStorageUri.fsPath, "bin");
}

function commandWorks(cmd, args) {
  try {
    const res = spawnSync(cmd, args, {
      stdio: "ignore",
      timeout: 4000,
      shell: false,
    });
    return !res.error && res.status === 0;
  } catch {
    return false;
  }
}

function resolveConfiguredOrStored(context, settingKey, binaryStem) {
  const configured = vscode.workspace.getConfiguration("datatree").get(settingKey);
  if (configured && configured !== binaryStem) {
    return configured;
  }
  const stored = path.join(storageBinDir(context), `${binaryStem}${exeSuffix()}`);
  if (fs.existsSync(stored)) {
    return stored;
  }
  return configured || binaryStem;
}

function httpsGetBuffer(url, redirectsLeft = 5) {
  return new Promise((resolve, reject) => {
    if (redirectsLeft < 0) {
      reject(new Error("Too many HTTP redirects while downloading DataTree release asset."));
      return;
    }
    const req = https.get(
      url,
      {
        headers: {
          "User-Agent": "DataTree-VSCode-Extension",
          Accept: "application/vnd.github+json, application/octet-stream, */*",
        },
      },
      (res) => {
        if (
          res.statusCode &&
          res.statusCode >= 300 &&
          res.statusCode < 400 &&
          res.headers.location
        ) {
          res.resume();
          const nextUrl = new URL(res.headers.location, url).toString();
          resolve(httpsGetBuffer(nextUrl, redirectsLeft - 1));
          return;
        }
        if (res.statusCode !== 200) {
          res.resume();
          reject(new Error(`HTTP ${res.statusCode} fetching ${url}`));
          return;
        }
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("end", () => resolve(Buffer.concat(chunks)));
      },
    );
    req.on("error", reject);
  });
}

function selectAssetPredicate() {
  if (process.platform === "win32" && process.arch === "x64") {
    return (name) => name.endsWith("-windows-portable-x86_64.zip");
  }
  if (process.platform === "linux" && process.arch === "x64") {
    return (name) => name.endsWith("-linux-x86_64.tar.gz");
  }
  if (process.platform === "darwin" && process.arch === "arm64") {
    return (name) => name.endsWith("-macos-aarch64-apple-darwin-cli.tar.gz");
  }
  if (process.platform === "darwin" && process.arch === "x64") {
    return (name) => name.endsWith("-macos-x86_64-apple-darwin-cli.tar.gz");
  }
  return null;
}

function parseExpectedSha256(sumsText, assetName) {
  for (const rawLine of sumsText.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) {
      continue;
    }
    const match = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(line);
    if (match && path.basename(match[2].trim()) === assetName) {
      return match[1].toLowerCase();
    }
  }
  return null;
}

function extractArchive(archivePath, destDir) {
  fs.mkdirSync(destDir, { recursive: true });
  if (archivePath.endsWith(".zip")) {
    const ps = spawnSync(
      "powershell.exe",
      [
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        `Expand-Archive -LiteralPath '${archivePath.replace(/'/g, "''")}' -DestinationPath '${destDir.replace(/'/g, "''")}' -Force`,
      ],
      { stdio: "pipe" },
    );
    if (ps.status !== 0) {
      throw new Error(
        `Expand-Archive failed: ${(ps.stderr || Buffer.alloc(0)).toString()}`,
      );
    }
  } else {
    const tar = spawnSync("tar", ["-xzf", archivePath, "-C", destDir], {
      stdio: "pipe",
    });
    if (tar.status !== 0) {
      throw new Error(`tar extraction failed: ${(tar.stderr || Buffer.alloc(0)).toString()}`);
    }
    for (const stem of ["datatree", "edirstat", "datatree-mcp"]) {
      const target = path.join(destDir, stem);
      if (fs.existsSync(target)) {
        fs.chmodSync(target, 0o755);
      }
    }
  }
}

async function downloadLatestBinaries(context) {
  const predicate = selectAssetPredicate();
  if (!predicate) {
    throw new Error(
      `Automatic binary bootstrap is not available for ${process.platform}-${process.arch}. Build from source with: cargo build --release -p edirstat -p edirstat-mcp`,
    );
  }

  return vscode.window.withProgress(
    {
      location: vscode.ProgressLocation.Notification,
      title: "DataTree: Downloading verified release binaries from GitHub...",
    },
    async () => {
      const metaBuf = await httpsGetBuffer(GITHUB_RELEASE_API);
      const release = JSON.parse(metaBuf.toString("utf8"));
      const assets = Array.isArray(release.assets) ? release.assets : [];
      const archiveAsset = assets.find((a) => predicate(a.name));
      if (!archiveAsset) {
        throw new Error(
          `No prebuilt archive for ${process.platform}-${process.arch} found in release ${release.tag_name}.`,
        );
      }
      const sumsAsset = assets.find((a) => a.name === "SHA256SUMS.txt");

      const archiveBuf = await httpsGetBuffer(archiveAsset.browser_download_url);
      if (sumsAsset) {
        const sumsBuf = await httpsGetBuffer(sumsAsset.browser_download_url);
        const expected = parseExpectedSha256(sumsBuf.toString("utf8"), archiveAsset.name);
        if (!expected) {
          throw new Error(`Asset ${archiveAsset.name} missing from SHA256SUMS.txt`);
        }
        const actual = crypto.createHash("sha256").update(archiveBuf).digest("hex");
        if (actual !== expected) {
          throw new Error(
            `SHA-256 mismatch for ${archiveAsset.name}: expected ${expected}, got ${actual}`,
          );
        }
      }

      const binDir = storageBinDir(context);
      fs.mkdirSync(binDir, { recursive: true });
      const tmpArchive = path.join(binDir, archiveAsset.name);
      fs.writeFileSync(tmpArchive, archiveBuf);
      try {
        extractArchive(tmpArchive, binDir);
      } finally {
        try {
          fs.unlinkSync(tmpArchive);
        } catch {
          // ignore cleanup failure
        }
      }

      const mcpBin = path.join(binDir, `datatree-mcp${exeSuffix()}`);
      if (!fs.existsSync(mcpBin)) {
        throw new Error(`Extracted archive did not contain ${path.basename(mcpBin)}`);
      }
      vscode.window.showInformationMessage(
        `DataTree ${release.tag_name} binaries installed and verified.`,
      );
      return mcpBin;
    },
  );
}

async function ensureMcpBinary(context, forceDownload = false) {
  if (!forceDownload) {
    const candidate = resolveConfiguredOrStored(context, "mcpPath", "datatree-mcp");
    if (commandWorks(candidate, ["--help"])) {
      return candidate;
    }
  }
  if (!bootstrapPromise) {
    bootstrapPromise = downloadLatestBinaries(context).finally(() => {
      bootstrapPromise = null;
    });
  }
  return bootstrapPromise;
}

async function runJson(context, args) {
  const mcpBin = await ensureMcpBinary(context, false);
  return new Promise((resolve, reject) => {
    const child = spawn(mcpBin, args, { shell: false });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => {
      stdout += chunk.toString();
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
    });
    child.on("error", (err) => reject(err));
    child.on("close", (code) => {
      if (code !== 0) {
        reject(new Error(stderr.trim() || stdout.trim() || `datatree-mcp exited ${code}`));
        return;
      }
      try {
        resolve(JSON.parse(stdout.trim()));
      } catch (err) {
        reject(new Error(`Invalid JSON from datatree-mcp: ${stdout}\n${err}`));
      }
    });
  });
}

function updateStatus(summary) {
  if (!statusItem) {
    return;
  }
  if (!summary) {
    statusItem.text = "DataTree";
    statusItem.tooltip = "DataTree disk usage";
    return;
  }
  const allocated = Number(summary.allocated || 0);
  const gib = allocated / 1024 / 1024 / 1024;
  statusItem.text = `DataTree ${summary.engine || "?"} ${gib.toFixed(1)} GiB`;
  statusItem.tooltip = `${summary.path}\nengine=${summary.engine} files=${summary.files} dirs=${summary.dirs}`;
}

async function scanFolder(context) {
  const picked = await vscode.window.showOpenDialog({
    canSelectFiles: false,
    canSelectFolders: true,
    canSelectMany: false,
    openLabel: "Scan with DataTree",
  });
  if (!picked || picked.length === 0) {
    return;
  }
  const folder = picked[0].fsPath;
  await vscode.window.withProgress(
    {
      location: vscode.ProgressLocation.Notification,
      title: `DataTree scanning ${folder}`,
    },
    async () => {
      const summary = await runJson(context, ["scan", folder, "--json"]);
      lastSummary = summary;
      updateStatus(summary);
      const channel = vscode.window.createOutputChannel("DataTree");
      channel.appendLine(JSON.stringify(summary, null, 2));
      channel.show(true);
    },
  );
}

async function suggestCleanups(context) {
  const defaultFolder =
    (vscode.workspace.workspaceFolders && vscode.workspace.workspaceFolders[0]
      ? vscode.workspace.workspaceFolders[0].uri.fsPath
      : null) || (lastSummary && lastSummary.path);
  if (!defaultFolder) {
    vscode.window.showInformationMessage("Open a workspace folder or run DataTree: Scan Folder first.");
    return;
  }
  await vscode.window.withProgress(
    {
      location: vscode.ProgressLocation.Notification,
      title: `DataTree analyzing cleanups in ${defaultFolder}`,
    },
    async () => {
      const cleanups = await runJson(context, ["cleanups", "--path", defaultFolder, "--json"]);
      const channel = vscode.window.createOutputChannel("DataTree");
      channel.appendLine(JSON.stringify(cleanups, null, 2));
      channel.show(true);
    },
  );
}

async function openGui(context) {
  const folder =
    (vscode.workspace.workspaceFolders && vscode.workspace.workspaceFolders[0]
      ? vscode.workspace.workspaceFolders[0].uri.fsPath
      : null) || (lastSummary && lastSummary.path);
  if (!folder) {
    vscode.window.showErrorMessage("No folder to open in DataTree.");
    return;
  }
  await ensureMcpBinary(context, false);
  const guiBin = resolveConfiguredOrStored(context, "guiPath", "datatree");
  spawn(guiBin, [folder], {
    detached: true,
    stdio: "ignore",
    shell: false,
  }).unref();
}

function showSummary() {
  if (!lastSummary) {
    vscode.window.showInformationMessage("No DataTree summary yet. Run DataTree: Scan Folder.");
    return;
  }
  vscode.window.showInformationMessage(
    `${lastSummary.engine}  files=${lastSummary.files}  dirs=${lastSummary.dirs}  allocated=${lastSummary.allocated}`,
  );
}

function activate(context) {
  statusItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 10);
  statusItem.command = "datatree.showSummary";
  updateStatus(null);
  statusItem.show();

  context.subscriptions.push(
    statusItem,
    vscode.commands.registerCommand("datatree.scanFolder", () =>
      scanFolder(context).catch((err) => vscode.window.showErrorMessage(String(err))),
    ),
    vscode.commands.registerCommand("datatree.suggestCleanups", () =>
      suggestCleanups(context).catch((err) => vscode.window.showErrorMessage(String(err))),
    ),
    vscode.commands.registerCommand("datatree.openGui", () =>
      openGui(context).catch((err) => vscode.window.showErrorMessage(String(err))),
    ),
    vscode.commands.registerCommand("datatree.installBinaries", () =>
      ensureMcpBinary(context, true).catch((err) => vscode.window.showErrorMessage(String(err))),
    ),
    vscode.commands.registerCommand("datatree.showSummary", showSummary),
  );

  if (vscode.lm && typeof vscode.lm.registerMcpServerDefinitionProvider === "function") {
    context.subscriptions.push(
      vscode.lm.registerMcpServerDefinitionProvider("datatree", {
        provideMcpServerDefinitions: async () => {
          const Stdio = vscode.McpStdioServerDefinition;
          if (!Stdio) {
            return [];
          }
          try {
            const mcpBin = await ensureMcpBinary(context, false);
            return [new Stdio("DataTree", mcpBin, ["mcp"], {})];
          } catch {
            const fallback = resolveConfiguredOrStored(context, "mcpPath", "datatree-mcp");
            return [new Stdio("DataTree", fallback, ["mcp"], {})];
          }
        },
      }),
    );
  }
}

function deactivate() {}

module.exports = { activate, deactivate };
