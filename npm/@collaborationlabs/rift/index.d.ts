export interface Options {
  database?: string
}

export interface AtOptions extends Options {
  at?: string
}

export interface CreateOptions extends Options {
  from?: string
  name?: string
  into?: string
  copyAll?: boolean
  hooks?: boolean
  exclude?: string[]
  include?: string[]
  git?: boolean
  /** Whether `.git` entries below the copy's root are copied (a nested repository's, a submodule's pointer file). Default true. */
  nestedGit?: boolean
  defaultExcludes?: boolean
}

/** A rift `create` made, and what its copy could not carry over from the source. */
export interface Created {
  path: string
  /** Entries whose copy has the copying account's owner or group: the system refused their own. */
  ownersNotKept: number
  /** Extended attributes left off a copy: the system refused them (macOS's `com.apple.rootless`). */
  attributesNotKept: number
  /** Sockets, FIFOs and device files left out of the copy (git's file-system monitor keeps a socket in a repository's `.git`). */
  specialFilesLeftOut: number
  /** Entries the system would not let this account read (a file it may not open, a folder it may not list or enter), left out whole: their paths relative to the workspace copied (the registered workspace holding `from`). An entry of the root's own `.git` fails the copy instead. */
  unreadableLeftOut: string[]
}

export interface RemoveOptions extends AtOptions {
  all?: boolean
  hooks?: boolean
}

export interface OfOptions extends Options {
  of?: string
}

export type RiftErrorCode =
  | "io"
  | "database"
  | "walk"
  | "invalid_path"
  | "cow_unavailable"
  | "initialization_required"
  | "workspace_not_initialized"
  | "missing_marker"
  | "unsupported_entry"
  | "unsafe_git"
  | "not_managed"
  | "marker_mismatch"
  | "unknown_marker"
  | "already_exists"
  | "missing_rift"
  | "inside_source"
  | "invalid_config"
  | "invalid_filter"
  | "invalid_options"
  | "linked_worktree_requires_no_git"
  | "hook_failed"
  | "invalid_request"
  | "panic"
  | "serialization"

export class RiftError extends Error {
  code: RiftErrorCode
  path?: string
  constructor(input: { code: RiftErrorCode; message: string; path?: string })
}

export function init(options?: AtOptions): null
/** `report`: answer with what the copy could not carry over, beside the path. */
export function create(options: CreateOptions & { report: true }): Created
export function create(options?: CreateOptions & { report?: false }): string
export function create(options: CreateOptions & { report: boolean }): string | Created
export function remove(options?: RemoveOptions & { all: true }): string[]
export function remove(options?: RemoveOptions): void
export function list(options?: OfOptions): string[]
export function ancestors(options?: OfOptions): string[]
export function gc(options?: Options): string[]
