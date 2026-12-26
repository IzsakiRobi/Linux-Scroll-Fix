mod config;
mod engine;

pub use config::{
    AccelerationCurve, AnalyzerMode, AxisConfig, Config, ConfigError, Direction, MiddleClick,
};
pub use engine::{Axis, Frame, ScrollEngine};
