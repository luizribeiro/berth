use roost_auth::ProjectSpec;
use roost_spec::validate_defaults;

use crate::{
    NoStatus, Resource,
    declare::collection,
    validate::{prefixed, text, validate},
};

pub type Project = Resource<ProjectSpec, NoStatus>;

collection! {
    Project(ProjectSpec, PutRequest),
    id: "project", path: "/v1/access/projects", manifest: projects as "projects",
    target: Project, guests: Never,
    read: (ProjectRead, Local),
    write: (ProjectModify, Home, uses: [Outside(Handout)]),
    PROJECT_LIST: "List projects",
    PROJECT_GET: "Show a project",
    PROJECT_PUT: "Create or replace a project",
    PROJECT_DELETE: "Delete a project",
}

validate! {
    ProjectSpec: |project, issues| {
        text(issues, "description", &project.description);
        prefixed(issues, "defaults", validate_defaults(&project.defaults));
    }
}
