import { Glass } from "glisse"

// A decorative layer lets headers and navigation keep their native landmarks.
export function GlassSurface() {
  return <Glass aria-hidden="true" className="admin-glass-layer" variant="regular" />
}
