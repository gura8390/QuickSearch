use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ops::Deref,
    path::{Path, PathBuf},
};
use quick_search::{engine::Index, query::ExeScope};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SearchCategory {
    #[default]
    All,
    Applications,
    Exe,
    Folders,
    Other,
}

impl SearchCategory {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Applications => "应用程序",
            Self::Exe => "EXE",
            Self::Folders => "文件夹",
            Self::Other => "其他文件",
        }
    }

    pub(crate) fn exe_scope(self) -> ExeScope {
        match self {
            Self::Exe => ExeScope::Only,
            Self::Other => ExeScope::Exclude,
            _ => ExeScope::Any,
        }
    }

    pub(crate) fn applications(self) -> bool {
        self == Self::Applications
    }
}

pub(crate) struct ApplicationIndex {
    index: Index,
    locations: HashMap<String, PathBuf>,
}

impl ApplicationIndex {
    pub(crate) fn discover() -> Result<Self> {
        let mut locations = HashMap::new();
        let index = Index::from_application_entries(
            crate::app_catalog::discover()?.into_iter().map(|entry| {
                let target = entry.target.to_string_lossy().into_owned();
                if let Some(location) = entry.location {
                    locations.insert(target.clone(), location);
                }
                (entry.name, target)
            }),
        )?;
        Ok(Self { index, locations })
    }

    pub(crate) fn location(&self, id: usize) -> Option<&Path> {
        let target = self.index.parent_path(id);
        self.locations
            .get(target)
            .map(PathBuf::as_path)
            .or_else(|| Path::new(target).is_absolute().then(|| Path::new(target)))
    }
}

impl Deref for ApplicationIndex {
    type Target = Index;
    fn deref(&self) -> &Index {
        &self.index
    }
}

pub(crate) fn target(index: &Index, id: usize, applications: bool) -> PathBuf {
    if applications {
        PathBuf::from(index.parent_path(id))
    } else {
        index.full_path(id)
    }
}
