use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;
use anyhow::{Context, Result};

pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    pub fn new() -> Result<Self> {
        let path = dirs::config_local_dir()
            .context("Não foi possível encontrar LOCALAPPDATA")?
            .join("AgnesProvider")
            .join("tokens.txt");
        
        Ok(Self { path })
    }

    pub fn ensure_dir(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(())
    }

    pub fn load(&self) -> Result<Vec<String>> {
        self.ensure_dir()?;
        
        if !self.path.exists() {
            fs::write(&self.path, "")?;
            return Ok(Vec::new());
        }

        let content = fs::read_to_string(&self.path)?;
        // Ordem de inserção preservada: o índice exibido em `list` e em
        // `remove` precisa ser o mesmo entre execuções.
        let mut seen = std::collections::HashSet::new();
        let mut tokens = Vec::new();
        for line in content.lines() {
            let token = line.trim();
            if token.is_empty() || token.starts_with('#') {
                continue;
            }
            if seen.insert(token.to_string()) {
                tokens.push(token.to_string());
            }
        }

        Ok(tokens)
    }

    pub fn add(&self, token: &str) -> Result<()> {
        self.ensure_dir()?;
        
        let mut tokens = self.load()?;
        let token = token.trim().to_string();
        
        if tokens.contains(&token) {
            println!("Token já cadastrado.");
            return Ok(());
        }

        tokens.push(token);
        let content = tokens.join("\n");
        fs::write(&self.path, content)?;
        
        println!("Token adicionado. Total: {}", tokens.len());
        Ok(())
    }

    /// Máscara preservando 8 primeiros e 4 últimos caracteres.
    /// Opera por `char` e não por byte: token não-ASCII fatiaria em meio a
    /// uma sequência UTF-8 e derrubaria o processo inteiro.
    pub fn mask(token: &str) -> String {
        let chars: Vec<char> = token.chars().collect();
        if chars.len() <= 12 {
            return "*".repeat(chars.len());
        }
        let head: String = chars[..8].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{}{}{}", head, "*".repeat(chars.len() - 12), tail)
    }

    pub fn list(&self, show: bool) -> Result<()> {
        let tokens = self.load()?;
        
        if tokens.is_empty() {
            println!("Nenhum token cadastrado.");
            return Ok(());
        }

        for (i, token) in tokens.iter().enumerate() {
            let display = if show { token.clone() } else { Self::mask(token) };
            println!("[{}] {}", i + 1, display);
        }
        
        Ok(())
    }

    /// Momento da última gravação do arquivo. O proxy compara este valor a
    /// cada requisição para recarregar o pool sem reiniciar.
    pub fn modified(&self) -> Option<SystemTime> {
        self.path.metadata().ok().and_then(|m| m.modified().ok())
    }

    /// Converte a entrada do usuário em índice: posição 1-based ou sufixo do
    /// token. Sufixo ambíguo não escolhe nada, para não apagar o token errado.
    pub fn resolve(tokens: &[String], query: &str) -> Option<usize> {
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        if let Ok(n) = query.parse::<usize>() {
            if (1..=tokens.len()).contains(&n) {
                return Some(n - 1);
            }
        }
        let mut hits = tokens.iter().enumerate().filter(|(_, t)| t.ends_with(query));
        let (index, _) = hits.next()?;
        hits.next().is_none().then_some(index)
    }

    pub fn save(&self, tokens: &[String]) -> Result<()> {
        self.ensure_dir()?;
        let content = tokens.join("\n");
        fs::write(&self.path, content)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_never_panics_on_multibyte_token() {
        // "é" ocupa 2 bytes: fatiamento por byte explodiria aqui.
        assert_eq!(TokenStore::mask("ééééaaaabbbbccccdddd"), "ééééaaaa********dddd");
        assert_eq!(TokenStore::mask("short"), "*****");
        assert_eq!(TokenStore::mask("sk-agnet-0123456789"), "sk-agnet*******6789");
    }

    #[test]
    fn resolve_accepts_position_and_unique_suffix_only() {
        let tokens = vec!["sk-aa1".to_string(), "sk-bb2".to_string(), "sk-cc3".to_string()];
        assert_eq!(TokenStore::resolve(&tokens, "2"), Some(1));
        assert_eq!(TokenStore::resolve(&tokens, "bb2"), Some(1));
        assert_eq!(TokenStore::resolve(&tokens, "9"), None);
        assert_eq!(TokenStore::resolve(&tokens, ""), None);

        // "1234" não é posição válida aqui, então vira busca de sufixo.
        let numeric = vec!["key-1234".to_string(), "key-9".to_string()];
        assert_eq!(TokenStore::resolve(&numeric, "1234"), Some(0));
        assert_eq!(TokenStore::resolve(&numeric, "1"), Some(0));

        // Sufixo ambíguo não escolhe: apagar o token errado custa mais caro.
        let dup = vec!["x1z".to_string(), "y1z".to_string()];
        assert_eq!(TokenStore::resolve(&dup, "1z"), None);
        assert_eq!(TokenStore::resolve(&dup, "2"), Some(1));
    }
}
