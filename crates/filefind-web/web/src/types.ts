/**
 * TypeScript API contracts and shared view controller types for the filefind web UI.
 */

export type TabName = "overview" | "search" | "explorer" | "metrics";

export type DataSourceKind = "embedded_daemon" | "daemon_ipc" | "offline_database";

export interface DaemonStatusSnapshot {
  daemon_connected: boolean;
  source: DataSourceKind;
  state: string;
  indexed_files: number;
  indexed_directories: number;
  monitored_volumes: number;
  uptime_seconds: number;
  is_paused: boolean;
  index_generation: number;
  pending_changes: number;
  database_bytes: number;
}

export interface VolumeOverviewRow {
  id: number;
  mount_point: string;
  label: string | null;
  volume_type: string;
  is_online: boolean;
  file_count: number;
  directory_count: number;
  total_size: number;
  share_bps: number;
}

export interface CategoryBreakdown {
  category: string;
  label: string;
  file_count: number;
  total_bytes: number;
  share_bps: number;
}

export interface ExtensionBreakdown {
  extension: string;
  category: string;
  file_count: number;
  total_bytes: number;
  share_bps: number;
}

export interface HistogramBucket {
  key: string;
  label: string;
  count: number;
  total_bytes: number;
}

export interface DirectorySummaryDto {
  name: string;
  full_path: string;
  display_path: string;
  volume_id: number;
  size: number;
  direct_bytes: number;
  file_count: number;
  directory_count: number;
  share_bps: number;
}

export interface DirectoryNodeDto {
  name: string;
  full_path: string;
  display_path: string;
  is_directory: boolean;
  size: number;
  direct_bytes: number;
  file_count: number;
  directory_count: number;
  modified_time: number | null;
  volume_id: number;
  share_bps: number;
}

export interface LargestFileDto {
  name: string;
  full_path: string;
  display_path: string;
  size: number;
  modified_time: number | null;
  volume_id: number;
}

export interface DuplicateGroupSummary {
  stem: string;
  file_count: number;
  total_bytes: number;
  reclaimable_bytes: number;
  sample_paths: string[];
}

export interface DuplicateSummary {
  group_count: number;
  duplicate_file_count: number;
  reclaimable_bytes: number;
  top_groups: DuplicateGroupSummary[];
}

export interface BreadcrumbSegment {
  label: string;
  path: string;
}

export interface OverviewResponse {
  status: DaemonStatusSnapshot;
  total_files: number;
  total_directories: number;
  total_bytes: number;
  generation: number;
  volumes: VolumeOverviewRow[];
  volume_chart_svg: string;
  categories: CategoryBreakdown[];
  category_donut_svg: string;
  top_directories: DirectorySummaryDto[];
  duplicates: DuplicateSummary;
}

export interface FiletypesMetricsResponse {
  generation: number;
  total_files: number;
  total_bytes: number;
  by_count: boolean;
  categories: CategoryBreakdown[];
  extensions: ExtensionBreakdown[];
  extensions_chart_svg: string;
  category_donut_svg: string;
}

export interface DistributionsMetricsResponse {
  generation: number;
  total_files: number;
  total_bytes: number;
  by_bytes: boolean;
  size_histogram: HistogramBucket[];
  age_histogram: HistogramBucket[];
  size_histogram_svg: string;
  age_histogram_svg: string;
  largest_files: LargestFileDto[];
  largest_directories: DirectorySummaryDto[];
  duplicates: DuplicateSummary;
}

export interface ExplorerResponse {
  current_path: string;
  display_path: string;
  parent_path: string | null;
  breadcrumbs: BreadcrumbSegment[];
  total_size: number;
  total_files: number;
  total_directories: number;
  children: DirectoryNodeDto[];
  total_children: number;
  generation: number;
}

export interface SearchResultDto {
  name: string;
  full_path: string;
  display_path: string;
  is_directory: boolean;
  size: number;
  modified_time: number | null;
  volume_id: number;
  extension: string;
  category: string;
}

export interface SearchResponse {
  items: SearchResultDto[];
  total_matches: number;
  total_bytes: number;
  page: number;
  page_size: number;
  offset: number;
  limit: number;
  generation: number;
  elapsed_ms: number;
}

export interface ActionMessageResponse {
  ok: boolean;
  message: string;
  generation: number | null;
}

export interface FileActionItemResult {
  source_path: string;
  destination_path: string | null;
  ok: boolean;
  message: string | null;
}

export interface FileActionReport {
  succeeded: number;
  failed: number;
  index_status?: "up_to_date" | "pending" | "failed";
  results: FileActionItemResult[];
  warnings: string[];
}

export interface SearchPreset {
  query?: string;
  mode?: string;
  kind?: string;
  volumeId?: string;
  category?: string;
  extensions?: string;
  pathPrefix?: string;
  minSize?: string;
  maxSize?: string;
}

export interface AppRuntimeConfig {
  csrfToken: string;
  allowMutations: boolean;
  defaultPageSize: number;
}

export interface AppNavigator {
  config: AppRuntimeConfig;
  tooltip: HTMLElement;
  navigateToSearch: (preset: SearchPreset) => void;
  navigateToExplorer: (path: string, volumeId?: number | null) => void;
  notify: (message: string, tone?: "info" | "positive" | "warning" | "danger") => void;
  refreshActiveView: () => Promise<void>;
  rebindCharts: (root?: ParentNode) => void;
  updateVolumesList: (volumes: VolumeOverviewRow[]) => void;
}
