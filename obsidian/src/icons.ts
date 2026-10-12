import { addIcon } from "obsidian";

// Simple roadmap/kanban glyph: three lanes with a filled node.
export function registerIcons(): void {
  addIcon(
    "roadboard",
    `<rect x="3" y="4" width="18" height="16" rx="3" fill="none" stroke="currentColor" stroke-width="1.6"/>
     <line x1="9" y1="4" x2="9" y2="20" stroke="currentColor" stroke-width="1.2"/>
     <line x1="15" y1="4" x2="15" y2="20" stroke="currentColor" stroke-width="1.2"/>
     <circle cx="6" cy="9" r="1.6" fill="currentColor"/>
     <circle cx="12" cy="9" r="1.6" fill="currentColor"/>
     <circle cx="18" cy="9" r="1.6" fill="currentColor"/>
     <circle cx="6" cy="15" r="1.6" fill="currentColor" opacity="0.55"/>
     <circle cx="12" cy="15" r="1.6" fill="currentColor"/>
     <circle cx="18" cy="15" r="1.6" fill="currentColor" opacity="0.55"/>`
  );
}
