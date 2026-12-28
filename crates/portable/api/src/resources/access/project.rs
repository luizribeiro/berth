use roost_auth::ProjectSpec;

use crate::{NoStatus, Resource, declare::collection};

pub type Project = Resource<ProjectSpec, NoStatus>;

collection! {
    Project(ProjectSpec, PutRequest),
    id: "project", path: "/v1/access/projects", manifest: projects as "projects",
    target: Project, guests: Never,
    read: (ProjectRead, Local), write: (ProjectModify, Home),
    PROJECT_LIST: "List projects",
    PROJECT_GET: "Show a project",
    PROJECT_PUT: "Create or replace a project",
    PROJECT_DELETE: "Delete a project",
}
