package repair

// TrialVersion mirrors src/update.rs Trial in ~/.dialtone/update.json.
type TrialVersion struct {
	Version          string `json:"version"`
	SHA256           string `json:"sha256"`
	Starts           uint32 `json:"starts"`
	HadNeighbors     bool   `json:"had_neighbors"`
	BeatIntervalSecs uint64 `json:"beat_interval_secs"`
	InstalledUnix    uint64 `json:"installed_unix"`
}

// InstalledVersion mirrors src/update.rs Installed in ~/.dialtone/update.json.
type InstalledVersion struct {
	Version string `json:"version"`
	SHA256  string `json:"sha256"`
}

// UpdateState mirrors src/update.rs UpdateState in ~/.dialtone/update.json.
type UpdateState struct {
	Trial     *TrialVersion     `json:"trial"`
	Committed *InstalledVersion `json:"committed"`
	Bad       []string          `json:"bad"`
	Shared    string            `json:"shared,omitempty"`
}

// ProcessInfo describes a process discovered holding the supervisor log or running dialtone.
type ProcessInfo struct {
	PID                 int    `json:"pid"`
	Name                string `json:"name"`
	StartTime           string `json:"start_time,omitempty"`
	CommandLine         string `json:"-"`
	RedactedCommandLine string `json:"command_line,omitempty"`
	WorkingDir          string `json:"working_dir,omitempty"`
}

// NodeSnapshot is the read-only state collected from a local or remote Dialtone node.
type NodeSnapshot struct {
	Node                 string        `json:"node"`
	TargetOS             string        `json:"target_os"`
	StateDir             string        `json:"state_dir"`
	BinaryPath           string        `json:"binary_path"`
	StagedVersion        string        `json:"staged_version,omitempty"`
	RunningVersion       string        `json:"running_version,omitempty"`
	NodeRunning          bool          `json:"node_running"`
	RunningDialtonePIDs  []int         `json:"running_dialtone_pids,omitempty"`
	Update               UpdateState   `json:"update"`
	SupervisorKind       string        `json:"supervisor_kind,omitempty"`
	SupervisorPath       string        `json:"supervisor_path,omitempty"`
	SupervisorRunning    bool          `json:"supervisor_running"`
	SupervisorPIDs       []int         `json:"supervisor_pids,omitempty"`
	LogPath              string        `json:"log_path,omitempty"`
	LogOpenableForAppend bool          `json:"log_openable_for_append"`
	LogHolders           []ProcessInfo `json:"log_holders,omitempty"`
	PeerSeen             bool          `json:"peer_seen"`
	PeerCount            int           `json:"peer_count"`
	PeerDetail           string        `json:"peer_detail,omitempty"`
}

// RestartAction describes how dialtone will be brought back after clearing log holders.
type RestartAction string

const (
	RestartNone           RestartAction = "none"
	RestartWaitSupervisor RestartAction = "wait_supervisor"
	RestartStartService   RestartAction = "start_service"
)

// SkippedProcess records a holder that was intentionally not stopped or not relaunched.
type SkippedProcess struct {
	Process ProcessInfo `json:"process"`
	Reason  string      `json:"reason"`
}

// RelaunchSpec describes how a stopped long-running app will be started detached.
type RelaunchSpec struct {
	Process         ProcessInfo `json:"process"`
	Executable      string      `json:"executable"`
	Args            []string    `json:"args,omitempty"`
	WorkingDir      string      `json:"working_dir,omitempty"`
	DetachedPreview string      `json:"detached_preview,omitempty"`
}

// RepairPlan is the deterministic decision produced by Evaluate.
type RepairPlan struct {
	Healthy          bool             `json:"healthy"`
	Stuck            bool             `json:"stuck"`
	Reasons          []string         `json:"reasons,omitempty"`
	TargetVersion    string           `json:"target_version,omitempty"`
	RunningVersion   string           `json:"running_version,omitempty"`
	CommittedVersion string           `json:"committed_version,omitempty"`
	LogPath          string           `json:"log_path,omitempty"`
	Holders          []ProcessInfo    `json:"holders,omitempty"`
	ToStop           []ProcessInfo    `json:"to_stop,omitempty"`
	NeverStopSkipped []SkippedProcess `json:"never_stop_skipped,omitempty"`
	RestartAction    RestartAction    `json:"restart_action"`
	ToRelaunch       []RelaunchSpec   `json:"to_relaunch,omitempty"`
	OneShotSkipped   []SkippedProcess `json:"one_shot_skipped,omitempty"`
	Warnings         []string         `json:"warnings,omitempty"`
}

// RepairReport is the structured output of `dialtone repair update`.
type RepairReport struct {
	Schema        string       `json:"schema"`
	Node          string       `json:"node"`
	TargetOS      string       `json:"target_os"`
	Remote        bool         `json:"remote"`
	DryRun        bool         `json:"dry_run"`
	Status        string       `json:"status"`
	Version       string       `json:"version,omitempty"`
	StagedVersion string       `json:"staged_version,omitempty"`
	PeersSeen     bool         `json:"peers_seen"`
	PeerDetail    string       `json:"peer_detail,omitempty"`
	Verified      bool         `json:"verified"`
	Snapshot      NodeSnapshot `json:"snapshot"`
	Plan          RepairPlan   `json:"plan"`
	ActionsTaken  []string     `json:"actions_taken,omitempty"`
	Error         string       `json:"error,omitempty"`
}
