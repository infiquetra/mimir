//! Wave 3A GPU and vector canvases: the radial fitting
//! wheel and WGSL polar envelope (#640), the Sankey-DAG
//! industry canvas (#643), and the 2D/3D star map (#645).
//! Canvas colors come from [`crate::ui::tokens::TOKENS`]
//! like every other surface.

pub mod polar_wgpu;
pub mod radial_fit;
pub mod sankey_dag;
pub mod star_map_wgpu;
