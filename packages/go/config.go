package talonsearch

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// readIndexConfig reads one index's directory and schema from a talonsearch.json. The schema stays as
// it is written: a Schema would lose a setting it does not know, and one that is 0. Refuses to open one for
// writing on a server with copies: the leader's next state would undo the writes.
func readIndexConfig(name, configPath string, readOnly bool) (string, json.RawMessage, error) {
	raw, err := os.ReadFile(configPath)
	if err != nil {
		return "", nil, err
	}
	var config struct {
		DataDir string                                `json:"data_dir"`
		Indexes map[string]map[string]json.RawMessage `json:"indexes"`
		Cluster struct {
			Leader string `json:"leader"`
		} `json:"cluster"`
	}
	if err := json.Unmarshal(raw, &config); err != nil {
		return "", nil, fmt.Errorf("%s: %w", configPath, err)
	}
	if leader := config.Cluster.Leader; leader != "" && !readOnly {
		if strings.HasPrefix(leader, "$") {
			if value := os.Getenv(strings.Trim(leader, "${}")); value != "" {
				leader = value
			}
		}
		return "", nil, fmt.Errorf("the server of %s has copies, which take no writes: write to the leader, %s, or use OpenReadOnlyFromConfig", configPath, leader)
	}
	entry := config.Indexes[name]
	if entry == nil {
		return "", nil, fmt.Errorf("no index %q in %s", name, configPath)
	}
	delete(entry, "source")
	schema, err := json.Marshal(entry)
	if err != nil {
		return "", nil, err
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
	dir, schema, err := readIndexConfig(name, configPath, false)
	if err != nil {
		return nil, err
	}
	return OpenOrCreateNative(dir, &NativeOptions{schemaJSON: schema})
}

// OpenReadOnlyFromConfig opens an index that a server or another process writes to.
func OpenReadOnlyFromConfig(name, configPath string) (*TalonNativeIndex, error) {
	dir, _, err := readIndexConfig(name, configPath, true)
	if err != nil {
		return nil, err
	}
	return OpenReadOnlyLive(dir, nil)
}
