package talonsearch

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// readIndexConfig reads one index's directory and schema from a talonsearch.json.
func readIndexConfig(name, configPath string) (string, *Schema, error) {
	raw, err := os.ReadFile(configPath)
	if err != nil {
		return "", nil, err
	}
	var config struct {
		DataDir string             `json:"data_dir"`
		Indexes map[string]*Schema `json:"indexes"`
	}
	if err := json.Unmarshal(raw, &config); err != nil {
		return "", nil, fmt.Errorf("%s: %w", configPath, err)
	}
	schema := config.Indexes[name]
	if schema == nil {
		return "", nil, fmt.Errorf("no index %q in %s", name, configPath)
	}
	dir := config.DataDir
	if dir == "" {
		dir = "talonsearch-data"
	}
	if strings.HasPrefix(dir, "$") {
		variable := strings.Trim(dir, "${}")
		if dir = os.Getenv(variable); dir == "" {
			return "", nil, fmt.Errorf("environment variable %s is not set", variable)
		}
	}
	if !filepath.IsAbs(dir) {
		dir = filepath.Join(filepath.Dir(configPath), dir)
	}
	return filepath.Join(dir, name), schema, nil
}

// OpenFromConfig opens an index described in a talonsearch.json, creating it if absent.
func OpenFromConfig(name, configPath string) (*TalonNativeIndex, error) {
	dir, schema, err := readIndexConfig(name, configPath)
	if err != nil {
		return nil, err
	}
	return OpenOrCreateNative(dir, &NativeOptions{Schema: schema})
}

// OpenReadOnlyFromConfig opens an index that a server or another process writes to.
func OpenReadOnlyFromConfig(name, configPath string) (*TalonNativeIndex, error) {
	dir, _, err := readIndexConfig(name, configPath)
	if err != nil {
		return nil, err
	}
	return OpenReadOnlyLive(dir, nil)
}
