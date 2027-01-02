package talonsearch

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
)

// readIndexConfig reads one index's directory and schema from a talonsearch.json. The schema stays as
// it is written: a Schema would lose a setting it does not know.
func readIndexConfig(name, configPath string) (string, json.RawMessage, error) {
	raw, err := os.ReadFile(configPath)
	if err != nil {
		return "", nil, err
	}
	var config struct {
		DataDir string                                `json:"data_dir"`
		Indexes map[string]map[string]json.RawMessage `json:"indexes"`
	}
	if err := json.Unmarshal(raw, &config); err != nil {
		return "", nil, fmt.Errorf("%s: %w", configPath, err)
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

func customerFieldName(fields Fields) (string, error) {
	var found string
	for _, f := range fields {
		if slices.Contains(strings.Fields(f.Is), "customer") {
			if found != "" {
				return "", fmt.Errorf("`fields` has two of `customer`: `%s` and `%s`", found, f.Name)
			}
			found = f.Name
		}
	}
	return found, nil
}

// privateFieldNames are the fields that only a search with IncludePrivate looks at.
func privateFieldNames(fields Fields) []string {
	var found []string
	for _, f := range fields {
		if slices.Contains(strings.Fields(f.Is), "private") {
			found = append(found, f.Name)
		}
	}
	return found
}

func parseReadOnlyCustomerConfig(schemaRaw json.RawMessage) (bool, string, error) {
	var rawMap map[string]json.RawMessage
	if err := json.Unmarshal(schemaRaw, &rawMap); err != nil {
		return false, "", err
	}
	rawFlag, ok := rawMap["require_customer_filter"]
	if !ok {
		return false, "", nil
	}
	trimmed := bytes.TrimSpace(rawFlag)
	var requireCustomer bool
	switch {
	case bytes.Equal(trimmed, []byte("true")):
		requireCustomer = true
	case bytes.Equal(trimmed, []byte("false")):
		return false, "", nil
	default:
		return false, "", fmt.Errorf("`require_customer_filter` must be a boolean, got %s", string(trimmed))
	}
	var cfgFields Fields
	if rawFields, hasFields := rawMap["fields"]; hasFields && !bytes.Equal(bytes.TrimSpace(rawFields), []byte("null")) {
		if err := json.Unmarshal(rawFields, &cfgFields); err != nil {
			return false, "", err
		}
	}
	configuredCustomer, err := customerFieldName(cfgFields)
	if err != nil {
		return false, "", err
	}
	if configuredCustomer == "" {
		return false, "", fmt.Errorf("`require_customer_filter` requires a `customer` field in `fields`")
	}
	return requireCustomer, configuredCustomer, nil
}

// OpenFromConfig opens an index described in a talonsearch.json, creating it if absent.
func OpenFromConfig(name, configPath string) (*TalonNativeIndex, error) {
	dir, schema, err := readIndexConfig(name, configPath)
	if err != nil {
		return nil, err
	}
	return OpenOrCreateNative(dir, &NativeOptions{schemaJSON: schema})
}

// OpenReadOnlyFromConfig opens an index that a server or another process writes to.
func OpenReadOnlyFromConfig(name, configPath string) (*TalonNativeIndex, error) {
	dir, schemaRaw, err := readIndexConfig(name, configPath)
	if err != nil {
		return nil, err
	}
	requireCustomer, configuredCustomer, err := parseReadOnlyCustomerConfig(schemaRaw)
	if err != nil {
		return nil, err
	}
	var configured struct {
		Fields Fields `json:"fields"`
	}
	if err := json.Unmarshal(schemaRaw, &configured); err != nil {
		return nil, err
	}
	privates := privateFieldNames(configured.Fields)
	idx, err := OpenReadOnlyLive(dir, nil)
	if err != nil {
		return nil, err
	}
	if !requireCustomer && len(privates) == 0 {
		return idx, nil
	}
	stats, err := idx.Stats()
	if err != nil {
		idx.Close()
		return nil, err
	}
	kept := privateFieldNames(stats.Schema.Fields)
	for _, name := range privates {
		if !slices.Contains(kept, name) {
			idx.Close()
			return nil, fmt.Errorf("index '%s' was created before `%s` was `private`; rebuild it to change it", dir, name)
		}
	}
	if requireCustomer {
		if !stats.Schema.RequireCustomerFilter {
			idx.Close()
			return nil, fmt.Errorf("index '%s' was created without `require_customer_filter`; rebuild it to change it", dir)
		}
		storedCustomer, err := customerFieldName(stats.Schema.Fields)
		if err != nil {
			idx.Close()
			return nil, err
		}
		if storedCustomer != configuredCustomer {
			idx.Close()
			storedLabel := storedCustomer
			if storedLabel == "" {
				storedLabel = "none"
			}
			return nil, fmt.Errorf("index '%s' was created with customer field `%s`, not `%s`; rebuild it to change it", dir, storedLabel, configuredCustomer)
		}
	}
	return idx, nil
}
