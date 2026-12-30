//go:build !lithe_remote_e2e

package workbench

import (
	"strings"

	"github.com/1lck/Lithe-IDEA/desktop/internal/core"
)

// The local host in lithe-host.json predates session consoles and scoped delivery.
func officialGoDebugOutput(p *project) string { return strings.Join(p.debug.output, "\n") }

func applyOfficialGoEffects(a *App, owner core.PluginSettingsOwner, effects []string) {
	a.applyPluginSettingsEffects(owner, effects)
}
