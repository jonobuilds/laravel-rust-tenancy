use laravel::config::{Config, Env};
use laravel::foundation::ServiceProvider;

use crate::TenancyConfig;

/// Registers the package with an application.
///
/// ```no_run
/// use laravel::Application;
/// use laravel_tenancy::TenancyServiceProvider;
///
/// let app = Application::configure()
///     .with_providers(|providers| {
///         providers.add(TenancyServiceProvider);
///     })
///     .create();
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct TenancyServiceProvider;

impl ServiceProvider for TenancyServiceProvider {
    fn config(&self, config: &mut Config, _env: &Env) {
        config.set(TenancyConfig::default());
    }
}
