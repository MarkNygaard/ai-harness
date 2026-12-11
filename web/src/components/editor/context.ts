import { createContext, useContext } from "react";

/** Per-node actions exposed to the custom node (configure opens the drawer). */
export interface EditorActions {
  onConfigure: (id: string) => void;
  onDelete: (id: string) => void;
  selectedId: string | null;
  /** Fold a group into one step, or unfold it again. */
  onToggleGroup: (name: string) => void;
  /** Ask for a new name for a group, and give it to every step in it. */
  onRenameGroup: (name: string) => void;
  /** Take every step out of a group. The steps stay. */
  onUngroup: (name: string) => void;
}

export const EditorActionsContext = createContext<EditorActions>({
  onConfigure: () => {},
  onDelete: () => {},
  selectedId: null,
  onToggleGroup: () => {},
  onRenameGroup: () => {},
  onUngroup: () => {},
});

export const useEditorActions = () => useContext(EditorActionsContext);
