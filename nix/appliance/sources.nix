# What the appliance is made of, as berth_fleet_core::Sources, which counts milliseconds.
config: builtins.mapAttrs (_: seconds: seconds * 1000) config.berth.appliance.sources
