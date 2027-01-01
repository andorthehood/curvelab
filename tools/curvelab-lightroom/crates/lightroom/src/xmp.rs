//! Namespace-aware readers for Lightroom RDF properties.

use anyhow::{Context, Result, ensure};
use roxmltree::Node;

pub(super) const CRS: &str = "http://ns.adobe.com/camera-raw-settings/1.0/";
pub(super) const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

pub(super) fn document_property<'a, 'input>(
    rdf: Node<'a, 'input>,
    name: &str,
) -> Result<Option<Node<'a, 'input>>> {
    let mut property = None;
    for description in rdf
        .children()
        .filter(|node| node.has_tag_name((RDF, "Description")))
    {
        if let Some(node) = structured_property(description, name)? {
            ensure!(property.is_none(), "Duplicate Lightroom {name} property");
            property = Some(node);
        }
    }
    Ok(property)
}

pub(super) fn structured_property<'a, 'input>(
    parent: Node<'a, 'input>,
    name: &str,
) -> Result<Option<Node<'a, 'input>>> {
    ensure!(
        parent.attribute((CRS, name)).is_none(),
        "Expected Lightroom {name} to contain an RDF sequence"
    );
    let mut nodes = parent
        .children()
        .filter(|node| node.has_tag_name((CRS, name)));
    let result = nodes.next();
    ensure!(
        nodes.next().is_none(),
        "Duplicate Lightroom {name} property"
    );
    Ok(result)
}

pub(super) fn sequence_items<'a, 'input>(
    property: Node<'a, 'input>,
    name: &str,
) -> Result<Vec<Node<'a, 'input>>> {
    let mut nodes = property.children().filter(|node| node.is_element());
    let sequence = nodes
        .next()
        .with_context(|| format!("Missing RDF sequence in Lightroom {name}"))?;
    ensure!(
        sequence.has_tag_name((RDF, "Seq")) && nodes.next().is_none(),
        "Expected an RDF sequence in Lightroom {name}"
    );
    sequence
        .children()
        .filter(|node| node.is_element())
        .map(|node| {
            ensure!(
                node.has_tag_name((RDF, "li")),
                "Invalid RDF sequence item in Lightroom {name}"
            );
            Ok(node)
        })
        .collect()
}

/// XMP resources can be written either directly on rdf:li or using a nested
/// rdf:Description. Both describe the same list item.
pub(super) fn resource<'a, 'input>(item: Node<'a, 'input>) -> Result<Node<'a, 'input>> {
    let mut descriptions = item
        .children()
        .filter(|node| node.has_tag_name((RDF, "Description")));
    let Some(description) = descriptions.next() else {
        return Ok(item);
    };
    ensure!(
        item.children().filter(|node| node.is_element()).count() == 1
            && !item.attributes().any(|attr| attr.namespace() == Some(CRS)),
        "Ambiguous Lightroom RDF resource"
    );
    Ok(description)
}

pub(super) fn property<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Result<Option<&'a str>> {
    let mut values = node
        .children()
        .filter(|child| child.has_tag_name((CRS, name)));
    let element = values.next();
    let attribute = node.attribute((CRS, name));
    ensure!(
        values.next().is_none() && !(element.is_some() && attribute.is_some()),
        "Duplicate Lightroom {name} property"
    );
    if let Some(element) = element {
        ensure!(
            !element.children().any(|child| child.is_element()),
            "Expected Lightroom {name} to contain a simple value"
        );
        return Ok(Some(element.text().unwrap_or("").trim()));
    }
    Ok(attribute.map(str::trim))
}

pub(super) fn required<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Result<&'a str> {
    property(node, name)?
        .filter(|value| !value.is_empty())
        .with_context(|| format!("Missing Lightroom property {name}"))
}

pub(super) fn number(value: &str, name: &str) -> Result<f64> {
    let parsed = value
        .parse::<f64>()
        .with_context(|| format!("Invalid Lightroom property {name}"))?;
    ensure!(parsed.is_finite(), "Invalid Lightroom property {name}");
    Ok(parsed)
}

pub(super) fn required_number(node: Node<'_, '_>, name: &str) -> Result<f64> {
    number(required(node, name)?, name)
}

pub(super) fn optional_number(node: Node<'_, '_>, name: &str, default: f64) -> Result<f64> {
    property(node, name)?.map_or(Ok(default), |value| number(value, name))
}

pub(super) fn optional_bool(node: Node<'_, '_>, name: &str, error: &str) -> Result<Option<bool>> {
    let Some(value) = property(node, name)? else {
        return Ok(None);
    };
    if value.eq_ignore_ascii_case("true") {
        Ok(Some(true))
    } else if value.eq_ignore_ascii_case("false") {
        Ok(Some(false))
    } else {
        anyhow::bail!("{error} {name}")
    }
}
