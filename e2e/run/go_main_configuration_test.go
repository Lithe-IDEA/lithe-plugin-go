// This overlay runs against the desktop workbench, with the actual Go plugin
// and toolchain. See scripts/run/configurations.mjs. No user settings are read.
package workbench

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/1lck/Lithe-IDEA/desktop/internal/core"
	"github.com/1lck/Lithe-IDEA/desktop/internal/i18n"
	"github.com/1lck/Lithe-IDEA/desktop/internal/pluginstate"
	"github.com/1lck/Lithe-IDEA/desktop/internal/store"
	"github.com/vivaui/viva/gfx"
)

const goMainPluginID = "io.github.lithe-idea.go-support"

func goMainOptions(t *testing.T) Options {
	t.Helper()
	pkg := os.Getenv("LITHE_GO_MAIN_PACKAGE")
	if pkg == "" {
		t.Fatal("run with scripts/run/configurations.mjs or provide LITHE_GO_MAIN_PACKAGE")
	}
	data, err := os.ReadFile(filepath.Join(pkg, "plugin.json"))
	if err != nil {
		t.Fatal(err)
	}
	var manifest struct{ ID, Version string }
	if err := json.Unmarshal(data, &manifest); err != nil || manifest.ID != goMainPluginID {
		t.Fatalf("Go plugin manifest: %v, %q", err, manifest.ID)
	}
	plugins := t.TempDir()
	if err := os.CopyFS(filepath.Join(plugins, manifest.ID, manifest.Version), os.DirFS(pkg)); err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, settingsFile), []byte(`{"theme":"dark"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	prefs := store.At(dir)
	if err := pluginstate.New(prefs).SetEnabled(manifest.ID, true); err != nil {
		t.Fatal(err)
	}
	return Options{
		Kernel: &testKernel{Client: core.NewClient()}, PluginKernel: &testKernel{Client: core.NewClient()},
		PluginRoot: plugins, Store: prefs, Languages: []string{"zh-Hans"},
	}
}

// The normal launch exits. An edited launch serves until stopped, with a
// deadline in the fixture itself in case the host fails to shut it down.
const goMainSource = `package main
import ("fmt"; "net"; "os"; "path/filepath"; "strings"; "time")
func main() {
	dir, err := os.Getwd()
	if err != nil { panic(err) }
	fmt.Printf("%s|%s|%s|%s\n", service, os.Getenv("SERVICE_MODE"), strings.Join(os.Args[1:], ","), filepath.Base(dir))
	if os.Getenv("SERVICE_MODE") == "" { return }
	l, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127,0,0,1)})
	if err != nil { panic(err) }
	defer l.Close()
	if err := l.SetDeadline(time.Now().Add(90*time.Second)); err != nil { panic(err) }
	fmt.Println("accepting requests")
	if _, err := l.Accept(); err != nil { panic(err) }
}
`

func openGoMainProject(t *testing.T, h *harness, root string, modules int) *project {
	t.Helper()
	h.app.openProject(root)
	awaitStateWithin(t, h, 20*time.Second, "the project to open", func() bool { return h.app.project != nil })
	p := h.app.project
	h.app.post(func(a *App) { a.loadTitleRunConfigs(p) })
	key := core.RunTypeKey{PluginID: goMainPluginID, BuildSystemID: "go", Type: "build"}
	awaitStateWithinDiag(t, h, 30*time.Second, "Go modules and Go Build", func() bool {
		return p.runConfigsSettled() && p.runConfigs.runTypeKind(key) != nil && len(p.runTypeInstances(key)) == modules
	}, func() string {
		return fmt.Sprintf("build: %s, instances: %d, types: %d, notice: %s", p.build.failed, len(p.build.instances), len(p.runConfigs.types), lastNotice(h))
	})
	return p
}

func launchGoMain(t *testing.T, h *harness, p *project, dir, via, expected string) *runEntry {
	t.Helper()
	path := filepath.Join(p.root, dir, "main.go")
	h.app.post(func(a *App) { a.openFileAt(p, path, 1) })
	var d *document
	awaitStateWithinDiag(t, h, 25*time.Second, "Go main action for "+dir, func() bool {
		d = p.docs.byPath(path)
		return d != nil && p.selectedDocument(p.docs.group) == d && slices.Contains(d.actionPanel.lanes, "run")
	}, func() string { return fmt.Sprintf("opened=%v, notice=%s", d != nil, lastNotice(h)) })
	switch via {
	case "title bar":
		h.app.post(func(a *App) {
			a.chooseTitleConfiguration(p, "")
			a.titleRun(p)
		})
	case "gutter":
		for _, action := range d.actions {
			if action.Icon == "run" {
				cell := findGutterIconCell(t, d, action.Range.StartLine-1, slices.Index(d.actionPanel.lanes, "run"))
				h.sendClick(center(cell))
				break
			}
		}
	case "context menu":
		cell, ok := d.view.CaretRect()
		if !ok {
			t.Fatal("editor has not painted")
		}
		if err := h.driver.ClickButton(cell.X+1, cell.Y+cell.Height/2, gfx.PointerButtonSecondary); err != nil {
			t.Fatal(err)
		}
		label := i18n.SharedFormat(h.app.language(), "desktop.contextMenu.runFile", map[string]string{"name": d.name})
		awaitStateWithin(t, h, 5*time.Second, "Run file menu", func() bool { return h.hasPopupMenuItem(label) })
		h.sendClick(center(h.popupHit(label)))
	default:
		t.Fatalf("unknown launch action %q", via)
	}
	var run *runEntry
	awaitStateWithinDiag(t, h, 45*time.Second, "Go output "+expected, func() bool {
		cfg := p.titleConfiguration()
		if cfg == nil {
			return false
		}
		for _, entry := range p.build.runs {
			if entry.configuration == cfg.ID && strings.Contains(entry.output.all(), expected) {
				run = entry
				return true
			}
		}
		return false
	}, func() string {
		msg := fmt.Sprintf("configurations=%v notice=%s", listedNames(p), lastNotice(h))
		for _, entry := range p.build.runs {
			msg += fmt.Sprintf(", %s (%s) %s %s", entry.label, entry.configuration, entry.summary, entry.output.all())
		}
		return msg
	})
	t.Logf("%s: %s", run.label, run.output.all())
	return run
}

func configureGoService(t *testing.T, h *harness, p *project, service string) string {
	t.Helper()
	first := launchGoMain(t, h, p, service+"/cmd/server", "context menu", service+"|||server")
	awaitStateWithin(t, h, 20*time.Second, "first run to finish", func() bool { return !first.running })
	cfg := p.titleConfiguration()
	if first.outcome != runSucceeded || cfg.Name != service+"/cmd/server" || !runConfigEditable(*cfg) {
		t.Fatalf("first run: %s, configuration: %+v", first.summary, cfg)
	}
	id := cfg.ID
	h.app.post(func(a *App) { a.editRunConfiguration(p, id) })
	var f *runConfigForm
	dialog := &p.runConfigs.dialog
	awaitStateWithin(t, h, 10*time.Second, "the Go Build form", func() bool {
		draft := dialog.drafts[id]
		if !dialog.open || draft == nil || draft.form == nil {
			return false
		}
		f = draft.form
		return f.ready() && f.fields != nil
	})
	h.app.post(func(a *App) {
		*f.texts["name"] = service + " dev"
		*f.texts["programArguments"] = "--service \"" + service + " server\""
		*f.texts["workingDirectory"] = filepath.Join(p.root, service)
		*f.texts["field:goToolArguments"] = "-tags=localdev"
		f.environment = []*runConfigVariable{{name: "SERVICE_MODE", value: service + "-dev"}}
		a.runConfigFormEdited(p, f)
	})
	awaitStateWithin(t, h, 10*time.Second, "the edited form", func() bool { return len(f.environment) == 1 && !f.refreshing })
	applyDialog(t, h, p, runConfigDialogOK)
	if dialog.open {
		t.Fatalf("save failed: %v, %s, %s", f.errors, f.failure, dialog.failure)
	}
	return id
}

func TestGoMainAtWorkspaceRoot(t *testing.T) {
	root := t.TempDir()
	writeFixture(t, root, map[string]string{
		"go.mod":     "module example.com/root-app\n\ngo 1.23\n",
		"main.go":    "package main\nimport \"fmt\"\nfunc main() { fmt.Println(message) }\n",
		"message.go": "package main\nconst message = \"ROOT_READY\"\n",
	})
	h := newHarnessWithOptions(t, goMainOptions(t))
	h.app.reloadPluginLanguages()
	p := openGoMainProject(t, h, root, 1)
	entry := launchGoMain(t, h, p, ".", "title bar", "ROOT_READY")
	awaitStateWithin(t, h, 20*time.Second, "root run to finish", func() bool { return !entry.running })
	if entry.outcome != runSucceeded || p.titleConfiguration().Name != "example.com/root-app" {
		t.Fatalf("root launch: %s, configuration: %+v", entry.summary, p.titleConfiguration())
	}
}

func TestGoMainConfigurations(t *testing.T) {
	root := filepath.Join(t.TempDir(), "Go 服务")
	t.Setenv("SERVICE_MODE", "")
	for _, service := range []string{"orders", "billing"} {
		writeFixture(t, filepath.Join(root, service), map[string]string{
			"go.mod":                "module example.com/" + service + "\n\ngo 1.23\n",
			"cmd/server/main.go":    goMainSource,
			"cmd/server/service.go": "package main\nconst service = \"" + service + "\"\n",
			"cmd/server/dev.go":     "//go:build localdev\n\npackage main\nfunc init() { println(\"localdev enabled\") }\n",
		})
	}
	h := newHarnessWithOptions(t, goMainOptions(t))
	h.app.reloadPluginLanguages()
	p := openGoMainProject(t, h, root, 2)
	ids := map[string]string{}
	for _, service := range []string{"orders", "billing"} {
		ids[service] = configureGoService(t, h, p, service)
	}
	h.app.post(func(a *App) { a.closeProject() })
	awaitStateWithin(t, h, 15*time.Second, "project to close", func() bool { return h.app.project == nil })
	p = openGoMainProject(t, h, root, 2)
	local := filepath.Join(root, ".lithe", "run", "plugin", goMainPluginID+".local.toml")
	saved, err := os.ReadFile(local)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		h.app.post(func(a *App) {
			for _, op := range slices.Clone(p.build.running) {
				a.stopOperation(p, op)
			}
		})
		awaitStateWithin(t, h, 20*time.Second, "services to stop", func() bool { return len(p.build.running) == 0 })
	}()
	var active []*runEntry
	for _, launch := range []struct{ service, via string }{{"orders", "gutter"}, {"billing", "context menu"}} {
		service := launch.service
		expected := fmt.Sprintf("%[1]s|%[1]s-dev|--service,%[1]s server|%[1]s", service)
		entry := launchGoMain(t, h, p, service+"/cmd/server", launch.via, expected)
		awaitStateWithin(t, h, 10*time.Second, "service to be ready", func() bool {
			return strings.Contains(entry.output.all(), "accepting requests") && strings.Contains(entry.output.all(), "localdev enabled")
		})
		if entry.configuration != ids[service] || p.titleConfiguration().Name != service+" dev" {
			t.Fatalf("reused %s as %+v", service, p.titleConfiguration())
		}
		active = append(active, entry)
	}
	if after, err := os.ReadFile(local); err != nil || string(after) != string(saved) {
		t.Fatalf("the second launch rewrote the edited configurations: %v", err)
	}
	if !active[0].running || !active[1].running || active[0].configuration == active[1].configuration {
		t.Fatal("both independent services should be running")
	}
}
