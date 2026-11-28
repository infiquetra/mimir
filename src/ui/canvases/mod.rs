//! Wave 3A GPU and vector canvases: the radial fitting
//! wheel and WGSL polar envelope (#640), the Sankey-DAG
//! industry canvas (#643), and the 2D/3D star map (#645).
//! Canvas colors come from [`crate::ui::tokens::TOKENS`]
//! like every other surface.

pub mod polar_wgpu;
pub mod radial_fit;
pub mod sankey_dag;
//! Wave 3A GPU and vector canvases live here: the radial
//! fitting wheel and WGSL polar envelope (#640), the
//! Sankey-DAG industry canvas (#643), and the 2D/3D star
//! map (#645). This stub exists since #652 so Wave 3A
//! cards add sibling modules without file-creation or
//! `mod.rs` merge collisions. Canvas colors come from
//! [`crate::ui::tokens::TOKENS`] like every other surface.

pub mod star_map_wgpu;
